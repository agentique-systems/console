//! Real `consoled` processes and real client processes: the daemon's lifecycle on the client
//! protocol (spec §3.10 invariant, §6.1, §6.8, §7.1, §7.2, §7.5, §15.1 "Session host and
//! multiplexer", "Platform adapter contract tests"; F-012, F-021).
//!
//! The daemon outlives every way a client can go away, including the teardown of the client's
//! whole job object or process group; one daemon serves a channel however many start at once;
//! it exits when idle; a crashed daemon is replaced by the next connect and has another
//! instance ID; nothing leaks over many cycles.
//!
//! This target has its own `main` (`harness = false`, see `runner`).
//!
//! On Windows a client inside a job object that forbids breakaway cannot start a detached
//! daemon: the start is refused with `SpawnError::BreakawayRefused` (spec §6.8: the daemon is
//! "never inside a job the GUI or its launcher could close"). Cargo runs every test inside such
//! a job, so there the parts of scenarios that need an autostarted daemon check that nothing
//! was started and print a visible `SKIP:`; scenario 3 puts its launcher into such jobs on
//! purpose and expects the refusal.
//!
//! **How every process is stopped** is stated on each scenario and in `harness`: a daemon or
//! client the test starts directly is killed and reaped through its `Child` handle by a guard;
//! a daemon a client autostarted is detached, so it is asked to stop over its own unique
//! channel and the instance lock must be free afterwards. Nothing is ever killed by name or
//! by a bare process ID, and no console control event is sent.
//!
//! Lines that start with `MEASURE` carry the numbers for the report; `SKIP:` lines name what
//! could not run on this machine. `cargo nextest run --no-capture` (or `--success-output
//! final`) shows them.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use console_client::{
    Client, ClientError, ClientEvent, ClientOptions, DisconnectReason, Operation, Request,
    SpawnMethod,
};
use console_integration_tests::harness::{
    AUTOSTART_CONNECT_TIMEOUT, DaemonHarness, SAFETY_IDLE_EXIT_SECS, STEP, breakaway_refused,
    consoled_program, eventually, helper_program, hex, logged_instances, private_temp_dir,
    sweep_leftovers, wait_until,
};
use console_integration_tests::os::{self, OsError, ProcStats};
use console_integration_tests::raw::{RawClient, Received, Reply};
use console_integration_tests::runner::{self, Scenario};
use console_integration_tests::script::{ClientProcess, ClientScript, Line, Step};
use console_platform::dirs::Dirs;
use console_platform::process::ProcessHandle;
use console_protocol::client::{CURRENT, DAEMON_SUPPORTED, pb};
use console_protocol::common::handshake::{ClientKind, check_ack};
use console_protocol::common::{ErrorCode, RemoteError};
use console_protocol::{Channel, ProtocolVersion};
use consoled::{exit_code, log_message};

const CLI: ClientKind = ClientKind::Cli;

const SCENARIOS: &[Scenario] = &[
    ("two_client_processes_share_one_daemon", two_client_processes_share_one_daemon),
    (
        "clients_that_exit_or_are_killed_change_nothing_in_the_daemon",
        clients_that_exit_or_are_killed_change_nothing_in_the_daemon,
    ),
    (
        "a_launcher_in_a_job_without_breakaway_is_refused_and_starts_nothing",
        a_launcher_in_a_job_without_breakaway_is_refused_and_starts_nothing,
    ),
    (
        "a_launcher_in_nested_jobs_without_breakaway_is_refused_and_starts_nothing",
        a_launcher_in_nested_jobs_without_breakaway_is_refused_and_starts_nothing,
    ),
    (
        "the_daemon_survives_the_teardown_of_its_launchers_job_with_breakaway",
        the_daemon_survives_the_teardown_of_its_launchers_job_with_breakaway,
    ),
    (
        "the_daemon_survives_hangup_and_kill_of_its_launchers_process_group",
        the_daemon_survives_hangup_and_kill_of_its_launchers_process_group,
    ),
    (
        "a_daemon_inside_a_kill_on_close_job_dies_with_the_job",
        a_daemon_inside_a_kill_on_close_job_dies_with_the_job,
    ),
    (
        "a_reconnect_finds_the_same_instance_and_a_restart_a_new_one",
        a_reconnect_finds_the_same_instance_and_a_restart_a_new_one,
    ),
    (
        "a_crashed_daemon_is_replaced_by_the_next_connect",
        a_crashed_daemon_is_replaced_by_the_next_connect,
    ),
    (
        "sixteen_daemons_started_at_once_leave_exactly_one",
        sixteen_daemons_started_at_once_leave_exactly_one,
    ),
    (
        "a_client_at_the_idle_deadline_is_served_or_restarts_the_daemon",
        a_client_at_the_idle_deadline_is_served_or_restarts_the_daemon,
    ),
    (
        "a_daemon_left_behind_by_a_killed_test_process_is_swept",
        a_daemon_left_behind_by_a_killed_test_process_is_swept,
    ),
    (
        "two_thousand_connect_status_disconnect_cycles_leak_nothing",
        two_thousand_connect_status_disconnect_cycles_leak_nothing,
    ),
    (
        "a_never_reading_client_and_a_garbage_sender_do_not_delay_a_good_client",
        a_never_reading_client_and_a_garbage_sender_do_not_delay_a_good_client,
    ),
    ("idle_cost_with_one_connected_client", idle_cost_with_one_connected_client),
    (
        "version_skew_and_foreign_peers_are_refused_with_a_usable_error",
        version_skew_and_foreign_peers_are_refused_with_a_usable_error,
    ),
];

fn main() {
    runner::main(SCENARIOS)
}

// --- helpers -----------------------------------------------------------------------------------

/// A number for the report.
fn measure(text: &str) {
    println!("MEASURE {text}");
}

/// Something that could not run on this machine. Never silent.
fn skip(reason: &str) {
    println!("SKIP: {reason}");
}

/// The methods of a detached start (spec §6.8).
const DETACHED: [SpawnMethod; 4] =
    [SpawnMethod::Breakaway, SpawnMethod::NotInJob, SpawnMethod::Setsid, SpawnMethod::SystemdRun];

/// Whether a start method, as a helper reports it, is one of [`DETACHED`].
fn is_detached(method: &str) -> bool {
    DETACHED.iter().any(|detached| detached.to_string() == method)
}

fn client_count(client: &Client) -> anyhow::Result<u32> {
    Ok(client.daemon_status()?.clients)
}

/// The daemon instance ID of `client`, as the daemon logs it.
fn instance_of(client: &Client) -> String {
    hex(&client.daemon().instance.to_bytes())
}

/// Reads the stream until it reports the end of the connection.
fn expect_disconnected(events: &Receiver<ClientEvent>) -> anyhow::Result<DisconnectReason> {
    let deadline = Instant::now() + STEP;
    loop {
        match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(ClientEvent::Disconnected(reason)) => return Ok(reason),
            Ok(ClientEvent::Stream(_)) => {}
            Err(error) => bail!("the client was not told that its connection ended: {error}"),
        }
    }
}

fn count_lines(log: &str, message: &str) -> usize {
    log.lines().filter(|line| line.contains(message)).count()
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

/// Whether the daemon process `pid` logged that it stopped because a client asked it to.
///
/// An exit code of 0 does not prove a clean stop: Windows also ends the members of a closed
/// kill-on-close job with code 0. The line is the daemon's own word, written before it
/// released its instance lock.
fn logged_stop_by_request(log: &str, pid: u32) -> bool {
    let (pid, reason) =
        (format!("pid={pid}"), format!("reason={:?}", consoled::hub::StopReason::Requested));
    log.lines().filter(|line| line.contains(log_message::STOPPED)).any(|line| {
        let has = |field: &str| line.split_whitespace().any(|word| word == field);
        has(&pid) && has(&reason)
    })
}

fn millis(duration: Duration) -> String {
    format!("{:.3}", duration.as_secs_f64() * 1000.0)
}

/// The sample at `per_mille` of the way through the sorted samples.
fn percentile(sorted: &[Duration], per_mille: usize) -> Duration {
    sorted[(sorted.len() - 1) * per_mille / 1000]
}

/// `median / p95 / max` of the samples, in milliseconds. Sorts them.
fn spread(samples: &mut [Duration]) -> String {
    samples.sort();
    let at = |per_mille: usize| percentile(samples, per_mille);
    format!(
        "median {} ms, p95 {} ms, max {} ms",
        millis(at(500)),
        millis(at(950)),
        millis(at(1000))
    )
}

/// Kills and reaps every process in it on drop.
struct Children(Vec<Child>);

impl Drop for Children {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// --- 1. Two client processes, one daemon -------------------------------------------------------

/// Two client *processes* and the test's own client talk to one daemon at the same time: all
/// three find the same daemon instance, each gets its own answers, and when the processes
/// finish the daemon counts only the test's client again (spec §7.2, §7.5).
///
/// Processes: the daemon and both clients are children of the test, killed and reaped through
/// their `Child` handles by guards.
fn two_client_processes_share_one_daemon() -> anyhow::Result<()> {
    DaemonHarness::start_tagged("two")?.run(|daemon| {
        let observer = daemon.client(CLI)?;
        let instance = instance_of(&observer);
        let script = ClientScript::new().connect().gate().status(500);
        let mut a = daemon.client_process(&script)?;
        let mut b = daemon.client_process(&script)?;
        for helper in [&mut a, &mut b] {
            let connected = helper.expect("connected", STEP)?;
            ensure!(connected.field("instance") == Some(instance.as_str()), "{:?}", connected.text);
        }
        eventually("both client processes are clients", || {
            client_count(&observer).is_ok_and(|count| count == 3)
        })?;
        a.go()?;
        b.go()?;
        for helper in [&mut a, &mut b] {
            let status = helper.expect("status", STEP)?;
            ensure!(status.num("n")? == 500);
            ensure!(status.field("instance") == Some(instance.as_str()), "{:?}", status.text);
            ensure!((2..=3).contains(&status.num("clients")?), "{:?}", status.text);
            helper.finish()?;
        }
        eventually("both client processes are forgotten", || {
            client_count(&observer).is_ok_and(|count| count == 1)
        })?;
        Ok(())
    })
}

// --- 2. Graceful exit and hard kill ------------------------------------------------------------

/// A client process that exits in good order, leaves with requests in flight, or is
/// hard-killed (`TerminateProcess` / `SIGKILL`) while it floods the daemon, takes nothing with
/// it: the daemon keeps serving, it is the same daemon process, and the client count returns
/// to what it was (spec §3.10: "losing a client connection ... MUST NOT end a kernel session or
/// any process"; §7.5).
///
/// Processes: the daemon and every client are children of the test; guards kill and reap them
/// through their `Child` handles. The flooding client is additionally bounded to 30 s of life.
fn clients_that_exit_or_are_killed_change_nothing_in_the_daemon() -> anyhow::Result<()> {
    DaemonHarness::start_tagged("kill")?.run(|daemon| {
        let observer = daemon.client(CLI)?;
        let instance = observer.daemon().instance;

        // In good order.
        let mut polite = daemon.client_process(&ClientScript::new().connect().status(10))?;
        polite.expect("status", STEP)?;
        polite.finish()?;

        // With requests in flight, without reading a single answer.
        let pipeline = ClientScript::new().step(Step::RawPipeline { count: 5000 });
        let mut leaving = daemon.client_process(&pipeline)?;
        leaving.expect("pipelined", STEP)?;
        ensure!(leaving.wait_exit(STEP).is_some_and(|status| status.success()));

        // Hard-killed while it always has a request in flight.
        let flood =
            ClientScript::new().connect().step(Step::Flood).lifetime(Duration::from_secs(30));
        let mut flooding = daemon.client_process(&flood)?;
        flooding.expect("flooding", STEP)?;
        std::thread::sleep(Duration::from_millis(200));
        flooding.kill()?;

        eventually("the daemon has forgotten every client but the observer", || {
            client_count(&observer).is_ok_and(|count| count == 1)
        })?;
        let status = observer.daemon_status()?;
        ensure!(status.instance_id == instance.to_bytes(), "another daemon serves the channel");
        ensure!(daemon.daemon_running(), "the daemon died");
        let newcomer = daemon.client(CLI)?;
        ensure!(newcomer.same_daemon(&observer));
        ensure!(count_lines(&daemon.log(), log_message::LISTENING) == 1);
        Ok(())
    })
}

// --- 3. Teardown of the launcher's job / process group -----------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Teardown {
    /// One kill-on-close job without breakaway around the launcher (Windows).
    Job,
    /// Two such jobs, nested, around the launcher (Windows).
    NestedJobs,
    /// One kill-on-close job that allows breakaway around the launcher (Windows).
    JobWithBreakaway,
    /// `SIGHUP`, then `SIGKILL`, to the launcher's process group (Linux, macOS).
    ProcessGroup,
}

/// Spec §6.8: the daemon is "never inside a job the GUI or its launcher could close"; "if
/// breakaway is refused, the GUI starts the daemon through a per-user scheduled task
/// registered by the installer", and never through WMI; §20 risk "Daemon killed by launcher
/// job teardown on Windows".
///
/// A launcher process is put into a job object the test creates (kill-on-close, **no**
/// breakaway) before it does anything. Inside, it tries to autostart the daemon. The start is
/// refused with `SpawnError::BreakawayRefused` and the launcher's connect fails; from outside,
/// no daemon serves the channel, the instance lock is free, and no daemon logged that it
/// listens. (The scheduled task needs the installer and is not part of this test.)
///
/// Processes: the launcher is a child of the test (guard: `Child` handle) and the only process
/// the test assigns to its job; the job is created and owned by the test. The launcher ends by
/// itself after its failed step; closing the job ends it otherwise.
fn a_launcher_in_a_job_without_breakaway_is_refused_and_starts_nothing() -> anyhow::Result<()> {
    launcher_teardown(Teardown::Job)
}

/// The same with two of the test's jobs around the launcher, one nested in the other. (Under
/// cargo and nextest the launcher is in their jobs as well, so even the plain variant is
/// nested in practice.)
fn a_launcher_in_nested_jobs_without_breakaway_is_refused_and_starts_nothing() -> anyhow::Result<()>
{
    launcher_teardown(Teardown::NestedJobs)
}

/// The Windows survival case: the launcher is in a kill-on-close job of the test that allows
/// breakaway, as an IDE or a terminal may run the GUI. The launcher autostarts the daemon with
/// `CREATE_BREAKAWAY_FROM_JOB` (spec §6.8), the test closes the job, which ends the launcher,
/// and the daemon keeps serving, in no job at all.
///
/// Under cargo every test process is in cargo's own kill-on-close job, which forbids
/// breakaway, so the launcher's start is refused there: the scenario checks that nothing was
/// started and prints a visible `SKIP:`. It runs for real from a test process outside such a
/// job.
///
/// Processes: the launcher is a child of the test (guard: `Child` handle) and the only process
/// the test assigns to its job; the daemon is detached, pinned only to be watched, and stopped
/// by request.
fn the_daemon_survives_the_teardown_of_its_launchers_job_with_breakaway() -> anyhow::Result<()> {
    launcher_teardown(Teardown::JobWithBreakaway)
}

/// The Unix counterpart: the launcher leads a process group of its own, and the end of its
/// terminal session is played by `SIGHUP` followed by `SIGKILL` to that group. The daemon leads
/// its own session (spec §6.8) and must not notice.
fn the_daemon_survives_hangup_and_kill_of_its_launchers_process_group() -> anyhow::Result<()> {
    launcher_teardown(Teardown::ProcessGroup)
}

/// The control for the scenarios above: what they would see if the daemon were *not*
/// detached. A daemon that is a member of a kill-on-close job dies when the job is closed.
/// This is the failure the detached start prevents (spec §6.8).
///
/// Processes: the daemon is a child of the test and the only process the test assigns to its
/// job; the guard reaps it through the `Child` handle.
fn a_daemon_inside_a_kill_on_close_job_dies_with_the_job() -> anyhow::Result<()> {
    let job = match os::Job::kill_on_close() {
        Ok(job) => job,
        Err(OsError::Unsupported(why)) => {
            skip(why);
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    DaemonHarness::start_tagged("inside")?.run(move |daemon| {
        let child = daemon.daemon_child().context("the daemon is a child")?;
        job.assign(child)?;
        ensure!(job.contains_child(child)?);
        let client = daemon.client(CLI)?;
        let events = client.events();
        ensure!(client_count(&client)? == 1);

        job.close();
        let code = daemon.wait_exit(STEP).context("a daemon inside the closed job survived")?;
        expect_disconnected(&events)?;
        ensure!(matches!(daemon.client_no_autostart(CLI), Err(ClientError::NotRunning)));
        measure(&format!(
            "job-control: a consoled that is a member of a kill-on-close job ended with the job \
             (exit code {code})"
        ));
        Ok(())
    })
}

fn launcher_teardown(kind: Teardown) -> anyhow::Result<()> {
    // What will take the launcher down, prepared before anything is started.
    let mut jobs: Vec<os::Job> = Vec::new();
    let tag = match kind {
        Teardown::ProcessGroup => {
            if !os::HAS_PROCESS_GROUPS {
                skip(
                    "process groups and SIGHUP are POSIX facilities; this is the Unix \
                     counterpart of the job-object scenarios",
                );
                return Ok(());
            }
            "hup"
        }
        Teardown::Job | Teardown::NestedJobs | Teardown::JobWithBreakaway => {
            let wanted = if kind == Teardown::NestedJobs { 2 } else { 1 };
            for _ in 0..wanted {
                let job = if kind == Teardown::JobWithBreakaway {
                    os::Job::kill_on_close_with_breakaway()
                } else {
                    os::Job::kill_on_close()
                };
                match job {
                    Ok(job) => jobs.push(job),
                    Err(OsError::Unsupported(why)) => {
                        skip(why);
                        return Ok(());
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            match kind {
                Teardown::Job => "job",
                Teardown::NestedJobs => "jobs",
                _ => "jobok",
            }
        }
    };

    DaemonHarness::autostart_idle(tag, SAFETY_IDLE_EXIT_SECS)?.run(move |daemon| {
        ensure!(
            matches!(daemon.client_no_autostart(CLI), Err(ClientError::NotRunning)),
            "a daemon already serves the fresh channel"
        );
        let mut script = ClientScript::new()
            .autostart()
            .gate()
            .connect()
            .status(1)
            .watch()
            .lifetime(Duration::from_secs(60));
        if kind == Teardown::ProcessGroup {
            script = script.own_group();
        }
        let mut launcher = daemon.client_process(&script)?;

        // The launcher is in the test's job(s) before it does anything: its gate is closed.
        for (depth, job) in jobs.iter().enumerate() {
            match job.assign(launcher.child()) {
                Ok(()) => {}
                Err(error) if depth > 0 => {
                    skip(&format!("this system does not nest the test's job objects: {error:#}"));
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
            ensure!(
                job.contains_child(launcher.child())?,
                "the launcher is not in the test's job: the scenario would prove nothing"
            );
        }
        launcher.go()?;
        if matches!(kind, Teardown::Job | Teardown::NestedJobs) {
            return refused_inside_jobs(daemon, &mut launcher, jobs, kind);
        }

        // The launcher's own bound for starting the daemon, and a little for reporting it.
        let wait = AUTOSTART_CONNECT_TIMEOUT + Duration::from_secs(10);
        let connected = match launcher.expect("connected", wait) {
            Ok(connected) => connected,
            Err(error) if kind == Teardown::JobWithBreakaway => {
                // Refused because a job further out (cargo's) forbids breakaway?
                // The helper reported `refused`, then the failed connect step.
                let refused = format!("{error:#}").contains("forbids breakaway");
                ensure!(refused, "the launcher neither connected nor was refused: {error:#}");
                for job in jobs {
                    job.close();
                }
                ensure!(
                    matches!(daemon.client_no_autostart(CLI), Err(ClientError::NotRunning)),
                    "a daemon serves the channel after a refused start"
                );
                ensure!(daemon.lock_is_free(), "the instance lock is held after a refused start");
                skip(
                    "launcher-teardown JobWithBreakaway: the launcher's start was refused \
                     because a job of this test process further out (cargo's) forbids \
                     breakaway; nothing was started. Survival of the job's teardown needs a \
                     test process outside such a job",
                );
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let instance = connected.field("instance").context("instance")?.to_owned();
        let method = connected.field("method").unwrap_or("none").to_owned();
        ensure!(method != "none", "the launcher found a daemon instead of starting one");
        ensure!(is_detached(&method), "the daemon was not started detached: {method} (spec §6.8)");
        launcher.expect("status", STEP)?;

        // From outside, while the launcher's connection proves which process it is.
        let observer = daemon.client_no_autostart(CLI).context("the started daemon serves")?;
        ensure!(instance_of(&observer) == instance, "another daemon serves the channel");
        let daemon_pid = daemon.serving_pid(&observer)?;
        // Where a process's identity can be proven, the test pins the daemon (to watch it)
        // and looks at its job membership through the pin.
        let mut in_any_job = None;
        if os::HAS_PROCESS_HANDLES {
            daemon.adopt_daemon(daemon_pid)?;
            let process = daemon.adopted().context("the daemon was adopted")?;
            let any = os::in_any_job(process)?;
            ensure!(!any, "a detached daemon must be in no job at all");
            in_any_job = Some(any);
        }

        // The teardown. The test never kills the launcher itself.
        if kind == Teardown::ProcessGroup {
            os::hang_up_and_kill_group(launcher.child())?;
        } else {
            for job in jobs {
                job.close();
            }
        }
        let status = launcher.wait_exit(STEP).context("the launcher survived its teardown")?;
        // What it still reported before it died. Its output ends, so nothing that outlives it
        // holds its pipe.
        let rest = launcher.rest(STEP).context("the launcher's output did not end")?;
        // It was watching its connection when it died: it neither lost its connection nor
        // finished its script. (The exit code does not tell: Windows ends the members of a
        // closed job with code 0.)
        ensure!(rest.is_empty(), "the launcher was not simply killed: it reported {rest:?}");

        // From outside: the same daemon, still serving.
        if os::HAS_PROCESS_HANDLES {
            ensure!(daemon.daemon_running(), "the daemon died with its launcher");
        }
        eventually("the daemon has forgotten the dead launcher's connection", || {
            client_count(&observer).is_ok_and(|count| count == 1)
        })?;
        let again = daemon.client_no_autostart(CLI).context("no daemon serves the channel")?;
        ensure!(again.same_daemon(&observer), "another daemon serves the channel");

        measure(&format!(
            "launcher-teardown {kind:?}: spawn method {method}; daemon in any job: {}; launcher \
             autostart connect {} ms; launcher ended with {status}; the daemon (instance \
             {instance}) kept serving",
            in_any_job.map_or_else(|| "n/a".to_owned(), |any| any.to_string()),
            connected.field("ms").unwrap_or("?"),
        ));

        drop(again);
        drop(observer);
        // Stopped by request; the instance lock must be free afterwards.
        daemon.stop()?;
        let log = daemon.log();
        ensure!(count_lines(&log, log_message::LISTENING) == 1, "{log}");
        ensure!(count_lines(&log, log_message::STOPPED) == 1, "{log}");
        // Its own word that it stopped because it was asked to, not an exit code alone.
        ensure!(logged_stop_by_request(&log, daemon_pid), "{log}");
        Ok(())
    })
}

/// The rest of scenario 3 for a launcher inside the test's job objects (no breakaway): its
/// autostart is refused, its connect step fails, and nothing was started.
fn refused_inside_jobs(
    daemon: &DaemonHarness,
    launcher: &mut ClientProcess,
    jobs: Vec<os::Job>,
    kind: Teardown,
) -> anyhow::Result<()> {
    let refused =
        launcher.expect("refused", AUTOSTART_CONNECT_TIMEOUT + Duration::from_secs(10))?;
    ensure!(refused.text.contains("forbids breakaway"), "unexpected refusal: {:?}", refused.text);
    // The connect step failed after the report, and the launcher ended by itself.
    let status =
        launcher.wait_exit(STEP).context("the launcher did not end after its failed connect")?;
    let rest = launcher.rest(STEP).context("the launcher's output did not end")?;
    ensure!(
        rest.len() == 1 && rest[0].kind == "violation" && rest[0].text.starts_with("step=connect"),
        "the launcher went on after the refusal: {rest:?}"
    );
    for job in jobs {
        job.close();
    }

    // From outside: nothing was started.
    ensure!(
        matches!(daemon.client_no_autostart(CLI), Err(ClientError::NotRunning)),
        "a daemon serves the channel after a refused start"
    );
    ensure!(daemon.lock_is_free(), "the instance lock is held after a refused start");
    let log = daemon.log();
    ensure!(count_lines(&log, log_message::LISTENING) == 0, "a daemon was started:\n{log}");
    measure(&format!(
        "launcher-teardown {kind:?}: a launcher inside the test's kill-on-close job(s) without \
         breakaway was refused ({}); it ended with {status}; no daemon was started",
        refused.text
    ));
    Ok(())
}

// --- 4. Reconnect ------------------------------------------------------------------------------

/// Spec §7.2: "a **daemon instance ID** (random per daemon process; a different value on
/// reconnect means every sequence number the client holds is void)"; §7.5: a mutating request
/// is repeated with its operation ID.
///
/// A client that reconnects to the same daemon process finds the same instance ID, and an
/// operation it could not finish is repeated there with its first answer. After the daemon is
/// killed and another process serves the channel, the instance ID differs, and the operation
/// is not sent to the new process at all.
///
/// Processes: both daemons are children of the test (guards: `Child` handles); the first is
/// hard-killed through its handle.
fn a_reconnect_finds_the_same_instance_and_a_restart_a_new_one() -> anyhow::Result<()> {
    DaemonHarness::start_tagged("recon")?.run(|daemon| {
        let first = daemon.client(CLI)?;
        let instance = first.daemon().instance;
        let operation = Operation::new(Request::CreateWorkspace(pb::CreateWorkspace {
            name: "w".into(),
            roots: Vec::new(),
        }))?;
        let answer = first.perform(&operation);
        ensure!(answer.as_ref().err().and_then(ClientError::code) == Some(ErrorCode::Unsupported));
        drop(first);

        // A new connection to the same process.
        let again = daemon.client(CLI)?;
        ensure!(again.daemon().instance == instance, "a reconnect found another instance");
        let repeated = again.perform(&operation);
        ensure!(format!("{answer:?}") == format!("{repeated:?}"), "{answer:?} / {repeated:?}");
        let events = again.events();

        // A crash, and a new daemon process on the same channel.
        daemon.kill_daemon()?;
        let reason = expect_disconnected(&events)?;
        ensure!(reason != DisconnectReason::Local, "{reason:?}");
        ensure!(matches!(again.daemon_status(), Err(ClientError::Disconnected)));
        let fresh = daemon.restart()?;
        ensure!(fresh.daemon().instance != instance, "a new daemon process has the old instance");
        ensure!(!fresh.same_daemon(&again));
        let refused = fresh.perform(&operation);
        ensure!(matches!(refused, Err(ClientError::AnotherDaemon)), "{refused:?}");
        let logged = logged_instances(&daemon.log());
        ensure!(
            logged.len() == 2
                && logged[0].1 == hex(&instance.to_bytes())
                && logged[1].1 == instance_of(&fresh),
            "{logged:?}"
        );
        measure(&format!(
            "reconnect: same instance on reconnect; after a crash the new daemon has another \
             instance; an unfinished operation was repeated to the same daemon ({}) and refused \
             for the new one",
            answer.as_ref().err().map(ToString::to_string).unwrap_or_default()
        ));
        Ok(())
    })
}

// --- 5. Daemon crash and restart ---------------------------------------------------------------

/// A hard-killed daemon: its clients learn that the connection ended, and the next `connect`
/// with autostart brings up a new daemon on the same channel; nothing the dead daemon left
/// behind (endpoint, instance lock) blocks the start (spec §6.8 "Start and discovery"). The
/// time from `connect` to a usable connection is reported; M-07 (indicative only).
///
/// Processes: the first daemon and the watching client are children of the test (guards:
/// `Child` handles); the first daemon is hard-killed through its handle. The second daemon is
/// autostarted and detached, pinned only to be watched, and stopped by `stop_daemon { force }`
/// over its channel; the instance lock must be free afterwards; it runs with a 20 s idle exit
/// as a second net.
fn a_crashed_daemon_is_replaced_by_the_next_connect() -> anyhow::Result<()> {
    DaemonHarness::start_tagged("crash")?.run(|daemon| {
        let first_pid = daemon.daemon_pid().context("the daemon is a child")?;
        let client = daemon.client(CLI)?;
        let first_instance = client.daemon().instance;
        let events = client.events();
        let script = ClientScript::new().connect().watch();
        let mut watcher = daemon.client_process(&script)?;
        watcher.expect("connected", STEP)?;

        // The first life ends in a crash.
        daemon.kill_daemon()?;
        let reason = expect_disconnected(&events)?;
        ensure!(reason != DisconnectReason::Local, "{reason:?}");
        ensure!(matches!(client.daemon_status(), Err(ClientError::Disconnected)));
        // The client in the other process is told as well, and ends in good order.
        watcher.expect("disconnected", STEP)?;
        watcher.finish()?;
        ensure!(
            matches!(daemon.client_no_autostart(CLI), Err(ClientError::NotRunning)),
            "the dead daemon's endpoint still answers"
        );

        // The next connect with autostart brings up a new daemon on the same channel.
        daemon.enable_autostart(SAFETY_IDLE_EXIT_SECS)?;
        let begun = Instant::now();
        let second = match daemon.client(CLI) {
            Ok(second) => second,
            Err(error) if breakaway_refused(&error) => {
                ensure!(
                    matches!(daemon.client_no_autostart(CLI), Err(ClientError::NotRunning)),
                    "a refused start left a daemon serving the channel"
                );
                skip(&format!(
                    "crash-restart: the restart by autostart needs a detached daemon, and a job \
                     of this test process forbids breakaway ({}); the crash of the directly \
                     started daemon was checked",
                    error.root_cause()
                ));
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let cold_start = begun.elapsed();
        let spawned = second.spawned().context("the connect did not start a daemon")?;
        ensure!(DETACHED.contains(&spawned.method), "{spawned:?}");
        ensure!(second.daemon().instance != first_instance, "the new daemon has the old instance");
        let second_pid = daemon.serving_pid(&second)?;
        ensure!(second_pid != first_pid);
        // Pinned (where its identity can be proven) so that `stop` sees it exit with 0.
        if os::HAS_PROCESS_HANDLES {
            daemon.adopt_daemon(second_pid)?;
        }
        ensure!(client_count(&second)? == 1);

        // M-07 (indicative): reconnect to the running daemon, from connect to the first answer.
        let options = daemon.options_no_autostart(CLI);
        let mut reconnects = Vec::new();
        for _ in 0..50 {
            let begun = Instant::now();
            let again = Client::connect(&options)?;
            again.daemon_status()?;
            reconnects.push(begun.elapsed());
        }
        let reconnect = spread(&mut reconnects);
        drop(second);

        // Stopped by request; the instance lock must be free afterwards.
        daemon.stop()?;
        let log = daemon.log();
        let lives = BTreeSet::from([first_pid, second_pid]);
        ensure!(
            pids_that_logged(&log, log_message::LISTENING) == lives,
            "every life must have served exactly its own turn: {lives:?}\n{log}"
        );
        ensure!(count_lines(&log, log_message::LISTENING) == lives.len(), "{log}");
        ensure!(
            count_lines(&log, log_message::ENDPOINT_IN_USE) == 0,
            "a new daemon found the dead daemon's endpoint held:\n{log}"
        );
        // A clean stop is the daemon's own "stopped" line, not exit code 0 alone. The second
        // life wrote it, for the reason "requested"; the life that crashed wrote none.
        ensure!(
            pids_that_logged(&log, log_message::STOPPED) == BTreeSet::from([second_pid])
                && logged_stop_by_request(&log, second_pid),
            "{log}"
        );
        measure(&format!(
            "crash-restart: autostart method {}; connect-to-ready after a crash {} ms; \
             reconnect to the running daemon, connect to first answer, 50 samples: {reconnect} \
             (M-07 budget p95 < 300 ms; indicative)",
            spawned.method,
            millis(cold_start),
        ));
        Ok(())
    })
}

// --- 6. Single instance under pressure ---------------------------------------------------------

/// Spec §6.8 "Exactly one daemon runs per user per release channel": sixteen `consoled`
/// processes are started on one channel at the same moment. Exactly one serves; the other
/// fifteen exit with code 3 (another daemon holds the lock); none exits with code 4 (endpoint
/// held); nothing is left running.
///
/// Processes: all sixteen are children of the test, killed and reaped through their `Child`
/// handles by a guard. Fifteen exit by themselves; the serving one is stopped by request and
/// reaped through its handle.
fn sixteen_daemons_started_at_once_leave_exactly_one() -> anyhow::Result<()> {
    const DAEMONS: usize = 16;
    DaemonHarness::without_daemon("multi")?.run(|daemon| {
        let start = Arc::new(Barrier::new(DAEMONS));
        let threads: Vec<_> = (0..DAEMONS)
            .map(|_| {
                let mut command = daemon.daemon_command();
                let start = Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    command.spawn()
                })
            })
            .collect();
        // Every started process is under the guard before any error is looked at.
        let mut children = Children(Vec::new());
        let mut failure = None;
        for thread in threads {
            match thread.join() {
                Ok(Ok(child)) => children.0.push(child),
                Ok(Err(error)) => failure = Some(anyhow::Error::new(error)),
                Err(_) => failure = Some(anyhow::anyhow!("a spawning thread panicked")),
            }
        }
        if let Some(error) = failure {
            return Err(error.context("start consoled"));
        }

        let mut codes: Vec<Option<i32>> = vec![None; DAEMONS];
        let look = |children: &mut Children, codes: &mut Vec<Option<i32>>| {
            for (child, code) in children.0.iter_mut().zip(codes.iter_mut()) {
                if code.is_none()
                    && let Ok(Some(status)) = child.try_wait()
                {
                    *code = Some(status.code().unwrap_or(-1));
                }
            }
            codes.iter().flatten().count()
        };
        let settled = wait_until(STEP, || look(&mut children, &mut codes) >= DAEMONS - 1);
        ensure!(settled, "fewer than {} daemons gave up within {STEP:?}: {codes:?}", DAEMONS - 1);

        // Exactly one is left, and it serves.
        let serving: Vec<usize> = (0..DAEMONS).filter(|&i| codes[i].is_none()).collect();
        ensure!(serving.len() == 1, "exactly one daemon must be left running: {codes:?}");
        ensure!(
            !codes.contains(&Some(i32::from(exit_code::ENDPOINT_IN_USE))),
            "a daemon exited with code 4 (endpoint held): {codes:?}"
        );
        let gave_up = i32::from(exit_code::ALREADY_RUNNING);
        ensure!(
            codes.iter().flatten().all(|code| *code == gave_up),
            "every other daemon must exit with code 3: {codes:?}"
        );
        let server_pid = children.0[serving[0]].id();
        let mut client = None;
        eventually("the remaining daemon serves", || {
            client = daemon.client_no_autostart(CLI).ok();
            client.is_some()
        })?;
        let client = client.context("connected")?;
        ensure!(
            daemon.serving_pid(&client)? == server_pid,
            "a process other than the survivor serves"
        );
        ensure!(client_count(&client)? == 1);

        let log = daemon.log();
        let losers: BTreeSet<u32> =
            (0..DAEMONS).filter(|i| *i != serving[0]).map(|i| children.0[i].id()).collect();
        ensure!(
            pids_that_logged(&log, log_message::LISTENING) == BTreeSet::from([server_pid]),
            "{log}"
        );
        ensure!(count_lines(&log, log_message::LISTENING) == 1, "{log}");
        ensure!(pids_that_logged(&log, log_message::ALREADY_RUNNING) == losers, "{log}");
        ensure!(count_lines(&log, log_message::ENDPOINT_IN_USE) == 0, "{log}");

        // No orphan: the survivor stops on request, and all sixteen have been reaped.
        client.stop_daemon(false)?;
        let all_gone = wait_until(STEP, || look(&mut children, &mut codes) == DAEMONS);
        ensure!(all_gone, "the serving daemon did not exit after the stop request: {codes:?}");
        ensure!(codes[serving[0]] == Some(i32::from(exit_code::OK)), "{codes:?}");
        ensure!(daemon.lock_is_free(), "the instance lock is still held");
        ensure!(matches!(daemon.client_no_autostart(CLI), Err(ClientError::NotRunning)));
        measure(&format!(
            "single-instance: {DAEMONS} consoled processes started at once on one channel: 1 \
             served (exit 0 after the stop request), {} exited with code 3, 0 with code 4, 0 \
             left running",
            losers.len()
        ));
        Ok(())
    })
}

// --- 7. Idle exit and restart ------------------------------------------------------------------

/// One meeting of a client with the idle deadline.
#[derive(Debug, Clone, Copy)]
struct Race {
    /// When the client set out, relative to one idle period after it had left.
    offset_ms: i64,
    /// How long `connect` took.
    took: Duration,
    /// Whether a new daemon served it.
    restarted: bool,
}

/// Arrival times around the idle deadline, in milliseconds. Sleeping is only accurate to a
/// timer tick, which spreads the arrivals further.
const RACE_OFFSETS_MS: [i64; 10] = [-20, -12, -8, -4, -2, 0, 1, 2, 4, 8];

/// The longest a client that arrives at the idle deadline may take to be connected. The
/// slowest legitimate path is: the client starts a daemon that finds the old one still holding
/// the instance lock and gives up, and starts another one 3 s later (`console_client`'s
/// `RESTART_AFTER`). That fits several times over. The client's own timeout is 30 s
/// (`AUTOSTART_CONNECT_TIMEOUT`), so a meeting that takes longer than this bound is reported as
/// too slow, not as a hang.
const MEETING_BOUND: Duration = Duration::from_secs(15);

/// One channel, one client at a time: it leaves, comes back one idle period later, and must be
/// served, by the old daemon or by one it starts.
///
/// Processes: every daemon here is autostarted and detached, with `--idle-exit-secs 1`, so each
/// leaves by itself one second after its last client. The harness also stops the last one by
/// request and requires the instance lock to be free.
///
/// `None` when the first start was refused because a job of this test process forbids
/// breakaway (spec §6.8); then no daemon serves the channel.
fn race_chain(chain: usize, rounds: usize) -> anyhow::Result<Option<Vec<Race>>> {
    DaemonHarness::autostart_idle(&format!("race{chain}"), 1)?.run(|daemon| {
        let options = daemon.options(CLI);
        ensure!(options.connect_timeout > MEETING_BOUND);
        let mut races = Vec::new();
        let mut client = match Client::connect(&options).map_err(anyhow::Error::from) {
            Ok(client) => client,
            Err(error) if breakaway_refused(&error) => {
                ensure!(
                    matches!(daemon.client_no_autostart(CLI), Err(ClientError::NotRunning)),
                    "a refused start left a daemon serving the channel"
                );
                return Ok(None);
            }
            Err(error) => return Err(error.context("the first connect")),
        };
        for round in 0..rounds {
            let instance = client.daemon().instance;
            drop(client);
            let left = Instant::now();
            let offset_ms = RACE_OFFSETS_MS[(round + chain * 3) % RACE_OFFSETS_MS.len()];
            let arrive = if offset_ms < 0 {
                left + Duration::from_secs(1) - Duration::from_millis(offset_ms.unsigned_abs())
            } else {
                left + Duration::from_secs(1) + Duration::from_millis(offset_ms.unsigned_abs())
            };
            // The stimulus, not a synchronisation: be there when the deadline is.
            std::thread::sleep(arrive.saturating_duration_since(Instant::now()));

            let begun = Instant::now();
            client = Client::connect(&options).with_context(|| {
                format!("chain {chain} round {round}: a client at the idle deadline was not served")
            })?;
            let took = begun.elapsed();
            ensure!(
                took < MEETING_BOUND,
                "chain {chain} round {round} (offset {offset_ms} ms): the client was served, but \
                 only after {took:?} (bound {MEETING_BOUND:?})"
            );
            ensure!(client_count(&client)? == 1);
            let restarted = client.daemon().instance != instance;
            if restarted {
                // Nobody else uses this channel: a new daemon can only be this client's.
                ensure!(client.spawned().is_some(), "a new daemon appeared from nowhere");
            }
            races.push(Race { offset_ms, took, restarted });
        }
        drop(client);
        daemon.stop()?;
        let log = daemon.log();
        ensure!(
            count_lines(&log, log_message::ENDPOINT_IN_USE) == 0,
            "a daemon found the endpoint of an exiting daemon held:\n{log}"
        );
        Ok(Some(races))
    })
}

/// Spec §6.1: the daemon "exits after 10 min *(tunable)* with no kernel sessions and no
/// clients". With `--idle-exit-secs 1` it exits with code 0 when nothing is attached, and a
/// client that arrives at the deadline is either served by it or finds it gone and starts a
/// new one. It never fails, never hangs, and is connected within [`MEETING_BOUND`] (15 s). The
/// race is run 50 times.
///
/// Processes: the daemon of the first part is a child of the test (guard: `Child` handle). The
/// daemons of the race are detached; see [`race_chain`].
fn a_client_at_the_idle_deadline_is_served_or_restarts_the_daemon() -> anyhow::Result<()> {
    const CHAINS: usize = 5;
    const ROUNDS: usize = 10;

    // Nothing attached: exit code 0, and the channel is free for the next daemon.
    let (harness, client) = DaemonHarness::start_idle("idle", 1)?;
    let idle_exit = harness.run(move |daemon| {
        drop(client);
        let begun = Instant::now();
        let code = daemon.wait_exit(Duration::from_secs(10))?;
        let idle_exit = begun.elapsed();
        ensure!(code == i32::from(exit_code::OK), "an idle daemon exited with code {code}");
        ensure!(matches!(daemon.client_no_autostart(CLI), Err(ClientError::NotRunning)));
        ensure!(daemon.lock_is_free(), "the idle daemon left its instance lock behind");
        let log = daemon.log();
        ensure!(count_lines(&log, log_message::IDLE_EXIT) == 1, "{log}");
        for line in log.lines().filter(|line| {
            line.contains(log_message::LISTENING)
                || line.contains(log_message::IDLE_EXIT)
                || line.contains(log_message::STOPPED)
        }) {
            println!("LOG {line}");
        }
        let again = daemon.restart()?;
        ensure!(client_count(&again)? == 1);
        drop(again);
        let code = daemon.wait_exit(Duration::from_secs(10))?;
        ensure!(code == i32::from(exit_code::OK), "the second idle daemon exited with {code}");
        Ok(idle_exit)
    })?;

    // The race: five channels side by side, ten meetings each.
    let chains: Vec<_> =
        (0..CHAINS).map(|chain| std::thread::spawn(move || race_chain(chain, ROUNDS))).collect();
    let mut races = Vec::new();
    let mut refused = 0;
    let mut failures = Vec::new();
    for (chain, thread) in chains.into_iter().enumerate() {
        match thread.join() {
            Ok(Ok(Some(chain_races))) => races.extend(chain_races),
            Ok(Ok(None)) => refused += 1,
            Ok(Err(error)) => failures.push(format!("chain {chain}: {error:#}")),
            Err(_) => failures.push(format!("chain {chain} panicked")),
        }
    }
    ensure!(failures.is_empty(), "{}", failures.join("\n"));
    if refused > 0 {
        // Every chain runs in this process, so every one of them is in the same jobs.
        ensure!(refused == CHAINS, "only {refused} of {CHAINS} chains were refused");
        skip(
            "idle-exit: the race at the idle deadline needs autostarted, detached daemons, and \
             a job of this test process forbids breakaway (spec §6.8); the idle exit itself \
             was checked",
        );
        measure(&format!(
            "idle-exit: exit code 0 after {} ms with --idle-exit-secs 1",
            millis(idle_exit)
        ));
        return Ok(());
    }
    ensure!(races.len() == CHAINS * ROUNDS);

    let longest = |restarted: bool| {
        races.iter().filter(|race| race.restarted == restarted).map(|race| race.took).max()
    };
    let show = |time: Option<Duration>| time.map_or_else(|| "n/a".to_owned(), millis);
    let restarted = races.iter().filter(|race| race.restarted).count();
    let slowest = races.iter().max_by_key(|race| race.took).context("there were races")?;
    measure(&format!(
        "idle-exit: exit code 0 after {} ms with --idle-exit-secs 1; race at the deadline, {} \
         meetings: {} served by the idle daemon (slowest connect {} ms), {} restarted the \
         daemon (slowest connect {} ms), 0 failed or hung; slowest of all {} ms at offset {} ms \
         (bound 15000 ms)",
        millis(idle_exit),
        races.len(),
        races.len() - restarted,
        show(longest(false)),
        restarted,
        show(longest(true)),
        millis(slowest.took),
        slowest.offset_ms
    ));
    Ok(())
}

// --- The third net -----------------------------------------------------------------------------

/// A detached daemon survives the test that started it; when that test process is itself
/// killed, no guard runs. The harness leaves a marker per channel for that case, and the next
/// run (or `it-client sweep`) asks the leftover daemon to stop over its own channel.
///
/// A helper plays the killed test: it autostarts a daemon through a harness of its own and is
/// then hard-killed. Afterwards one sweep must leave the channel without a daemon, and the
/// daemon must have logged that it stopped by request (and exited with code 0), well before
/// its idle exit would have ended it.
///
/// Processes: the helper is a child of the test (guard: `Child` handle; it also ends itself
/// after 60 s). The daemon is detached and has a 20 s idle exit; it is stopped by the sweep's
/// `stop_daemon { force }`. The test pins it, proves its identity through the pin, and uses
/// the handle only to see it exit.
///
/// Files: the daemon's data directory belongs to this test, not to the helper that dies, and is
/// removed on every exit path.
fn a_daemon_left_behind_by_a_killed_test_process_is_swept() -> anyhow::Result<()> {
    let (dir, root) = private_temp_dir()?;
    let outcome = leave_a_daemon_behind_and_sweep(&root);
    if outcome.is_err() {
        // The helper is gone (its guard). If its daemon is still there, ask it to stop.
        sweep_leftovers();
    }
    // A daemon that has just stopped may hold its log file for a moment longer.
    let mut removed = Ok(());
    wait_until(STEP, || {
        removed = std::fs::remove_dir_all(&root);
        removed.is_ok() || !root.exists()
    });
    drop(dir);
    outcome?;
    ensure!(!root.exists(), "the test's data directory {} is left: {removed:?}", root.display());
    Ok(())
}

fn leave_a_daemon_behind_and_sweep(root: &Path) -> anyhow::Result<()> {
    let before = os::Stamp::now();
    let mut command = Command::new(helper_program()?);
    command.arg("leak").arg(root);
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    os::quiet(&mut command);
    let mut helper = Children(vec![command.spawn().context("start the helper")?]);
    let stdout = helper.0[0].stdout.take().context("the helper's output is a pipe")?;
    // Bounded by the helper's own lifetime.
    let mut text = String::new();
    BufReader::new(stdout).read_line(&mut text).context("read the helper's report")?;
    let line = Line::parse(text.trim_end());
    if let Some(refused) = line.as_ref().filter(|line| line.kind == "refused") {
        ensure!(
            refused.text.contains("forbids breakaway"),
            "unexpected refusal: {:?}",
            refused.text
        );
        skip(&format!(
            "sweep: the helper could not leave a detached daemon behind: a job of this test \
             process forbids breakaway, so its autostart was refused ({})",
            refused.text
        ));
        return Ok(());
    }
    let report = line
        .filter(|line| line.kind == "leaked")
        .with_context(|| format!("the helper did not leave a daemon behind: {text:?}"))?;
    let channel: Channel = report.field("channel").context("channel")?.parse()?;
    let instance = report.field("instance").context("instance")?.to_owned();
    let options = ClientOptions::new(channel.clone(), CLI);
    let log_file = Dirs::under_root(root, &channel).logs.join(consoled::logging::LOG_FILE_NAME);
    let log = || {
        std::fs::read(&log_file)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    };
    let daemon_pid = logged_instances(&log())
        .into_iter()
        .find(|(_, logged)| *logged == instance)
        .map(|(pid, _)| pid)
        .with_context(|| format!("no daemon logged instance {instance}:\n{}", log()))?;

    // Pinned while the helper's connection proves the ID; only to watch.
    let pinned = if os::HAS_PROCESS_HANDLES {
        let process = ProcessHandle::open(daemon_pid)?.context("the daemon is running")?;
        os::prove_identity(&process, &consoled_program()?, before)?;
        Some(process)
    } else {
        None
    };

    // The "test process" dies without a goodbye; its daemon stays.
    helper.0[0].kill().context("kill the helper")?;
    helper.0[0].wait().context("reap the helper")?;
    let killed = Instant::now();

    // Another test process that starts right now sweeps as well, so this sweep may find the
    // work done or in progress. Either way the daemon must be gone, by request.
    let sweep = sweep_leftovers();
    eventually("the leftover daemon is gone after the sweep", || {
        matches!(Client::connect(&options), Err(ClientError::NotRunning))
    })?;
    if let Some(process) = &pinned {
        let exit = process.wait(STEP)?;
        ensure!(exit == Some(0), "the leftover daemon did not exit cleanly: {exit:?}");
    }
    // Exit code 0 alone would not tell a clean stop from a job teardown or an idle exit: the
    // daemon's own log line does.
    eventually("the leftover daemon logged that it stopped by request", || {
        logged_stop_by_request(&log(), daemon_pid)
    })
    .with_context(log)?;
    let took = killed.elapsed();
    ensure!(
        took < Duration::from_secs(SAFETY_IDLE_EXIT_SECS / 2),
        "the daemon was gone only after {took:?}: that may have been its idle exit, not the sweep"
    );
    measure(&format!(
        "sweep: a daemon left behind by a killed test process was stopped by request {} ms \
         after the kill ({sweep:?})",
        millis(took)
    ));
    Ok(())
}

// --- 8. Soak -----------------------------------------------------------------------------------

/// Samples the daemon until two samples in a row agree on handles and threads.
fn settled_stats(daemon: &DaemonHarness) -> anyhow::Result<ProcStats> {
    let sample = || daemon.stats().context("the harness holds no handle to the daemon");
    let mut previous = sample()?;
    let deadline = Instant::now() + STEP;
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let current = sample()?;
        if (current.handles, current.threads) == (previous.handles, previous.threads) {
            return Ok(current);
        }
        ensure!(Instant::now() < deadline, "the daemon's handle and thread counts never settle");
        previous = current;
    }
}

/// 2,000 connect → handshake → status → disconnect cycles from four client processes against
/// one daemon, within 60 s (below the 120 s at which nextest ends a test, so that an overrun
/// fails with this scenario's message). Afterwards the daemon's handle count, thread count,
/// and working set are back within stated margins of the baseline, and no connection was
/// refused (the documented limit is 256 at a time; at most five are open).
///
/// The margins, and exactly what each one detects over the 2,000 cycles (a check trips when
/// the value after the soak is *more than* the margin above the baseline):
///
/// * handles +3: trips at +4, that is a leak of one handle per 500 cycles or more. A leak of
///   one handle per connection would be +2,000.
/// * threads +2: trips at +3, that is a leak of one thread per 667 cycles or more. The
///   allowance is for runtime helper threads that are started lazily.
/// * working set +1,024 KiB: trips above that. A leak of 1 KiB per cycle is +2,000 KiB and
///   trips; this check finds per-connection leaks, not small ones.
///
/// Processes: the daemon and the helpers are children of the test (guards: `Child` handles);
/// each helper is also bounded to 90 s of life.
fn two_thousand_connect_status_disconnect_cycles_leak_nothing() -> anyhow::Result<()> {
    const PROCESSES: u32 = 4;
    const CYCLES: u32 = 500;
    const WARM_UP: u32 = 50;
    const BUDGET: Duration = Duration::from_secs(60);
    const HANDLE_MARGIN: u32 = 3;
    const THREAD_MARGIN: u32 = 2;
    const WORKING_SET_MARGIN: u64 = 1024 * 1024;

    DaemonHarness::start_tagged("soak")?.run(|daemon| {
        let observer = daemon.client(CLI)?;
        let cycles = |count: u32| {
            ClientScript::new().gate().step(Step::Cycle { count }).lifetime(Duration::from_secs(90))
        };

        // Warm up, so that what the daemon allocates once is part of the baseline.
        let mut warm_up = daemon.client_process(&cycles(WARM_UP))?;
        warm_up.go()?;
        warm_up.expect("cycled", STEP)?;
        warm_up.finish()?;
        eventually("the warm-up's connections are gone", || {
            client_count(&observer).is_ok_and(|count| count == 1)
        })?;
        let baseline = settled_stats(daemon)?;

        let mut helpers = Vec::new();
        for _ in 0..PROCESSES {
            helpers.push(daemon.client_process(&cycles(CYCLES))?);
        }
        let begun = Instant::now();
        for helper in &mut helpers {
            helper.go()?;
        }
        let mut refused = 0;
        let mut slowest_ms = 0;
        for helper in &mut helpers {
            let left = (begun + BUDGET).saturating_duration_since(Instant::now());
            let cycled = helper
                .expect("cycled", left)
                .with_context(|| format!("the soak did not finish within {BUDGET:?}"))?;
            ensure!(cycled.num("n")? == u64::from(CYCLES), "{:?}", cycled.text);
            refused += cycled.num("refused")?;
            slowest_ms = slowest_ms.max(cycled.num("ms")?);
            helper.finish()?;
        }
        let elapsed = begun.elapsed();
        ensure!(elapsed <= BUDGET, "the soak took {elapsed:?}");
        let total = PROCESSES * CYCLES;
        ensure!(
            refused == 0,
            "{refused} of {total} connections were refused although at most {} clients were \
             connected at a time (the documented limit is 256)",
            PROCESSES + 1
        );
        // The clients' own account above is the proof; the daemon's log is a second witness.
        ensure!(
            count_lines(&daemon.log(), log_message::CONNECTION_REFUSED) == 0,
            "the daemon logged a refused connection"
        );
        eventually("the soak's connections are gone", || {
            client_count(&observer).is_ok_and(|count| count == 1)
        })?;

        // Back to the baseline, within the stated margins.
        let over = |after: &ProcStats| -> Vec<String> {
            let mut over = Vec::new();
            let mut check =
                |name: &str, base: Option<u64>, now: Option<u64>, margin: u64| match (base, now) {
                    (Some(base), Some(now)) if now > base + margin => {
                        over.push(format!("{name}: {base} -> {now} (margin +{margin})"));
                    }
                    (Some(_), Some(_)) => {}
                    _ if os::HAS_PROCESS_HANDLES => {
                        over.push(format!("{name}: not measured ({base:?} -> {now:?})"));
                    }
                    _ => {}
                };
            check(
                "handles",
                baseline.handles.map(u64::from),
                after.handles.map(u64::from),
                u64::from(HANDLE_MARGIN),
            );
            check(
                "threads",
                baseline.threads.map(u64::from),
                after.threads.map(u64::from),
                u64::from(THREAD_MARGIN),
            );
            check("working set bytes", baseline.working_set, after.working_set, WORKING_SET_MARGIN);
            over
        };
        let mut after = settled_stats(daemon)?;
        wait_until(STEP, || {
            after = daemon.stats().unwrap_or_default();
            over(&after).is_empty()
        });
        measure(&format!(
            "soak: {total} cycles (connect, handshake, status, disconnect) from {PROCESSES} \
             processes in {} ms ({:.0} cycles/s; slowest process {slowest_ms} ms); refused 0; \
             daemon baseline after {WARM_UP} warm-up cycles: {baseline}; after the soak: \
             {after}; margins: handles +{HANDLE_MARGIN}, threads +{THREAD_MARGIN}, working set \
             +{} KiB",
            millis(elapsed),
            f64::from(total) / elapsed.as_secs_f64(),
            WORKING_SET_MARGIN / 1024
        ));
        if !os::HAS_PROCESS_HANDLES && after == ProcStats::default() {
            skip(
                "the daemon's handle count, thread count, and resident memory are not \
                 measurable on this platform",
            );
        }
        let over = over(&after);
        ensure!(over.is_empty(), "the daemon did not return to its baseline: {}", over.join("; "));
        Ok(())
    })
}

// --- 9. Slow and hostile clients ---------------------------------------------------------------

/// Asks for the status `count` times and returns how long each round trip took.
fn round_trips(client: &Client, count: usize) -> anyhow::Result<Vec<Duration>> {
    let mut samples = Vec::with_capacity(count);
    for _ in 0..count {
        let sent = Instant::now();
        client.daemon_status()?;
        samples.push(sent.elapsed());
    }
    Ok(samples)
}

/// Spec §6.5 (bounded queues, fairness), §12.2 "IPC" (typed validation): a client in another
/// process that floods requests and never reads an answer, plus a process that keeps sending
/// garbage, do not hold up a well-behaved client. Stated bounds for the good client's round
/// trip while the two are at work: the 95th percentile stays below 50 ms (the bound leaves room
/// for a busy machine and still catches a daemon that serves the good client only between the
/// offenders' turns), and no single round trip takes 2 s (the guard against a hang).
///
/// Processes: the daemon and both offenders are children of the test (guards: `Child`
/// handles). The never-reading one is bounded to 60 s of life and killed through its handle;
/// the garbage sender makes a fixed number of connections and exits by itself.
fn a_never_reading_client_and_a_garbage_sender_do_not_delay_a_good_client() -> anyhow::Result<()> {
    const P95_BOUND: Duration = Duration::from_millis(50);
    const HANG_BOUND: Duration = Duration::from_secs(2);
    const GARBAGE_ROUNDS: u32 = 1500;
    DaemonHarness::start_tagged("hostile")?.run(|daemon| {
        let good = daemon.client(CLI)?;
        let mut alone = round_trips(&good, 500)?;

        let script = ClientScript::new().step(Step::RawUnread).lifetime(Duration::from_secs(60));
        let mut slow = daemon.client_process(&script)?;
        slow.expect("unread", STEP)?;
        eventually("the never-reading client is a client", || {
            client_count(&good).is_ok_and(|count| count == 2)
        })?;
        let script = ClientScript::new().gate().step(Step::Garbage { rounds: GARBAGE_ROUNDS });
        let mut hostile = daemon.client_process(&script)?;
        hostile.go()?;

        let mut samples = Vec::new();
        let garbage = loop {
            ensure!(samples.len() < 500_000, "the garbage sender never finished");
            samples.extend(round_trips(&good, 200)?);
            if let Some(garbage) = hostile.poll("garbage")? {
                break garbage;
            }
        };
        ensure!(
            garbage.num("closed")? == u64::from(GARBAGE_ROUNDS),
            "not every offending connection was closed with a typed error: {:?}",
            garbage.text
        );
        hostile.finish()?;
        // The never-reading client is still connected: the daemon holds its requests back and
        // never disconnects a client for reading late (spec §6.5).
        ensure!(client_count(&good)? == 2, "the never-reading client was disconnected");
        slow.kill()?;
        eventually("the never-reading client is forgotten", || {
            client_count(&good).is_ok_and(|count| count == 1)
        })?;

        let (alone_spread, slow_spread) = (spread(&mut alone), spread(&mut samples));
        let (p95, worst) = (percentile(&samples, 950), percentile(&samples, 1000));
        measure(&format!(
            "slow-and-hostile: good client's status round trip alone, 500 samples: \
             {alone_spread}; with a never-reading flooding process and a garbage process \
             ({GARBAGE_ROUNDS} offending connections), {} samples: {slow_spread}; bounds: p95 < \
             {} ms, max < {} ms",
            samples.len(),
            millis(P95_BOUND),
            millis(HANG_BOUND)
        ));
        ensure!(
            p95 < P95_BOUND,
            "the good client was slowed down: p95 {p95:?} with the offenders at work ({slow_spread})"
        );
        ensure!(worst < HANG_BOUND, "the good client was held up for {worst:?}");
        Ok(())
    })
}

// --- 10. Idle cost -----------------------------------------------------------------------------

/// The environment variable that sets the length of the idle window in seconds.
const IDLE_WINDOW_ENV: &str = "CONSOLE_IT_IDLE_WINDOW_SECS";

/// The idle window without that variable. Short, so that this measurement does not dominate
/// the suite; `CONSOLE_IT_IDLE_WINDOW_SECS=60` gives a longer one.
const DEFAULT_IDLE_WINDOW_SECS: u64 = 15;

/// The idle window: [`IDLE_WINDOW_ENV`] or the default. 5 to 90 s, so that the scenario ends
/// well before nextest's 120 s.
fn idle_window() -> anyhow::Result<Duration> {
    let secs = match std::env::var(IDLE_WINDOW_ENV) {
        Ok(text) => text.parse().with_context(|| format!("{IDLE_WINDOW_ENV}={text:?}"))?,
        Err(_) => DEFAULT_IDLE_WINDOW_SECS,
    };
    ensure!((5..=90).contains(&secs), "{IDLE_WINDOW_ENV} must be between 5 and 90, not {secs}");
    Ok(Duration::from_secs(secs))
}

/// Spec §1.5 M-09 (indicative): a daemon with one connected, silent client. The CPU time and
/// CPU cycles the daemon used in the window are reported.
///
/// The hard check: at most 250 ms of CPU time per 60 s of window, scaled with the window (62.5
/// ms for 15 s). That is about twice the M-09 daemon budget (0.2% of one core is 120 ms per
/// 60 s); the factor leaves room for the 15.6 ms step in which Windows accounts CPU time. A
/// daemon that polls or spins is far above it.
///
/// Processes: the daemon is a child of the test (guard: `Child` handle).
fn idle_cost_with_one_connected_client() -> anyhow::Result<()> {
    /// CPU time allowed per 60 s of idle window.
    const CPU_PER_MINUTE: Duration = Duration::from_millis(250);
    let window = idle_window()?;
    let cpu_bound = CPU_PER_MINUTE.mul_f64(window.as_secs_f64() / 60.0);
    DaemonHarness::start_tagged("m09")?.run(|daemon| {
        let client = daemon.client(CLI)?;
        ensure!(client_count(&client)? == 1);
        // Start-up work is over before the window opens.
        std::thread::sleep(Duration::from_secs(2));
        let before = daemon.stats().context("the daemon is a child")?;
        // The measurement window, not a synchronisation.
        std::thread::sleep(window);
        let after = daemon.stats().context("the daemon is a child")?;
        ensure!(daemon.daemon_running(), "the daemon exited with a client connected");
        ensure!(client_count(&client)? == 1);

        let cpu = match (before.cpu_time, after.cpu_time) {
            (Some(before), Some(after)) => Some(after.saturating_sub(before)),
            _ => None,
        };
        let cycles = match (before.cycles, after.cycles) {
            (Some(before), Some(after)) => Some(after.saturating_sub(before)),
            _ => None,
        };
        let Some(cpu) = cpu else {
            skip("the CPU time of the daemon is not measurable on this platform");
            return Ok(());
        };
        measure(&format!(
            "idle-cost (M-09, indicative): daemon with 1 idle connected client for {} s: CPU \
             time delta {} ms ({:.4}% of one core; M-09 daemon budget 0.2%; this scenario's \
             bound {} ms), CPU cycles delta {}; threads {} -> {}, handles {} -> {}, working set \
             {} -> {} KiB",
            window.as_secs(),
            millis(cpu),
            cpu.as_secs_f64() / window.as_secs_f64() * 100.0,
            millis(cpu_bound),
            cycles.map_or_else(|| "n/a".to_owned(), |cycles| cycles.to_string()),
            before.threads.map_or(0, u64::from),
            after.threads.map_or(0, u64::from),
            before.handles.map_or(0, u64::from),
            after.handles.map_or(0, u64::from),
            before.working_set.map_or(0, |bytes| bytes / 1024),
            after.working_set.map_or(0, |bytes| bytes / 1024),
        ));
        ensure!(
            cpu <= cpu_bound,
            "an idle daemon used {cpu:?} of CPU time in {window:?} (bound {cpu_bound:?}): it \
             polls or spins"
        );
        Ok(())
    })
}

// --- 11. Version skew and foreign peers --------------------------------------------------------

/// Spec §6.8 "Version skew", §7.2 "Same major means compatible; minor versions only add": a
/// client that offers only another protocol major (the earlier protocol, major 1, or a later
/// one) is refused with `INCOMPATIBLE_VERSION` and an error that says what the daemon speaks;
/// a client with a higher minor negotiates down to the daemon's and works. §7.2 client kinds:
/// a peer that says it is a session host is refused on the client endpoint with
/// `PERMISSION_DENIED` (the operating system's peer check is the platform's own contract test).
///
/// Processes: the daemon is a child of the test (guard: `Child` handle).
fn version_skew_and_foreign_peers_are_refused_with_a_usable_error() -> anyhow::Result<()> {
    DaemonHarness::start_tagged("skew")?.run(|daemon| {
        let bystander = daemon.client(CLI)?;
        let future_minor = ProtocolVersion::new(CURRENT.major, CURRENT.minor + 7);

        // Only another major.
        for major in [1, CURRENT.major + 1] {
            let mut raw = RawClient::connect(daemon.channel())?;
            let request = raw.send_hello(&[ProtocolVersion::new(major, 0)])?;
            let Reply::Error(error) = raw.reply(request, STEP)? else {
                bail!("a Hello with only major {major} was not answered with an error")
            };
            let error = RemoteError::from(error);
            ensure!(error.code == ErrorCode::IncompatibleVersion, "{error}");
            // Usable: it says what the daemon speaks, so the user can be told which side to
            // update.
            let versions =
                error.daemon.as_deref().context("the refusal names the daemon's versions")?;
            ensure!(versions.supported == DAEMON_SUPPORTED, "{versions:?}");
            ensure!(versions.version == env!("CARGO_PKG_VERSION"), "{versions:?}");
            ensure!(raw.recv(STEP) == Received::Closed, "the refused connection stays open");
        }
        ensure!(client_count(&bystander)? == 1, "a refused client is counted");

        // A session host on the client endpoint.
        let mut raw = RawClient::connect(daemon.channel())?;
        let request = raw.send_hello_as(ClientKind::Host, &[CURRENT])?;
        let Reply::Error(error) = raw.reply(request, STEP)? else {
            bail!("a session host's Hello on the client endpoint was not refused")
        };
        ensure!(RemoteError::from(error).code == ErrorCode::PermissionDenied);
        ensure!(raw.recv(STEP) == Received::Closed);

        // A higher minor: negotiated down, and everything works.
        let mut raw = RawClient::connect(daemon.channel())?;
        let ack = raw.handshake(&[future_minor])?;
        let accepted = check_ack(&ack, &[future_minor])?;
        ensure!(accepted.negotiated == CURRENT, "{ack:?}");
        ensure!(accepted.instance == bystander.daemon().instance);
        let request = raw.send(Request::DaemonStatus(pb::DaemonStatus {}))?;
        let Reply::DaemonStatus(status) = raw.reply(request, STEP)? else {
            bail!("the newer client got no status")
        };
        ensure!(status.clients == 2, "{status:?}");
        drop(raw);

        // Both a future major and the current one: the common major wins.
        let mut raw = RawClient::connect(daemon.channel())?;
        let ack = raw.handshake(&[ProtocolVersion::new(CURRENT.major + 1, 0), future_minor])?;
        ensure!(check_ack(&ack, &[future_minor])?.negotiated == CURRENT, "{ack:?}");
        drop(raw);

        eventually("the skewed clients are gone", || {
            client_count(&bystander).is_ok_and(|count| count == 1)
        })?;
        measure(&format!(
            "version-skew: Hello with only major 1 or {} -> INCOMPATIBLE_VERSION naming {:?} and \
             a close; a session host's Hello -> PERMISSION_DENIED; Hello with {future_minor} -> \
             negotiated {CURRENT}, status worked",
            CURRENT.major + 1,
            DAEMON_SUPPORTED
        ));
        Ok(())
    })
}
