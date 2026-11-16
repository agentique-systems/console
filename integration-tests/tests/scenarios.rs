//! Real `consoled` processes and real client processes (WP M0-11): the Milestone 0 exit
//! evidence and the groundwork for Spike C (spec §4.5 invariant, §6.1, §6.5, §6.7, §14.1
//! "Multiplexer", §14.3 Spike C, §19 "Windows job-object teardown", F-002, F-030).
//!
//! The daemon and its resources survive every way a client can go away, including the
//! teardown of the client's whole job object; clients reconnect and resume without gaps; two
//! clients agree; nothing leaks over many cycles.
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
//! Lines that start with `MEASURE` carry the numbers for the work-package report; `SKIP:`
//! lines name what could not run on this machine. `cargo nextest run --no-capture` (or
//! `--success-output final`) shows them.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use console_client::{
    Client, ClientError, ClientEvent, ClientOptions, DisconnectReason, SpawnMethod,
};
use console_domain::ResourceId;
use console_integration_tests::harness::{
    AUTOSTART_CONNECT_TIMEOUT, DaemonHarness, SAFETY_IDLE_EXIT_SECS, STEP, breakaway_refused,
    consoled_program, eventually, helper_program, sweep_leftovers, wait_until,
};
use console_integration_tests::os::{self, OsError, ProcStats};
use console_integration_tests::raw::{RawClient, Received};
use console_integration_tests::runner::{self, Scenario};
use console_integration_tests::script::{ClientProcess, ClientScript, Line, Step};
use console_integration_tests::shadow::ToyShadow;
use console_platform::dirs::Dirs;
use console_platform::process::ProcessHandle;
use console_protocol::handshake::check_ack;
use console_protocol::version::{CLIENT_SUPPORTED, CURRENT};
use console_protocol::{Channel, ProtocolVersion, RemoteError, pb};
use consoled::{exit_code, log_message};
use pb::client_frame::Body as Request;
use pb::server_frame::Body as Reply;

const CLI: pb::ClientKind = pb::ClientKind::Cli;

/// How long "and nothing else arrives" is watched for.
const QUIET: Duration = Duration::from_millis(300);

const SCENARIOS: &[Scenario] = &[
    ("two_client_processes_agree_on_one_resource", two_client_processes_agree_on_one_resource),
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
        "the_daemon_survives_hangup_and_kill_of_its_launchers_process_group",
        the_daemon_survives_hangup_and_kill_of_its_launchers_process_group,
    ),
    (
        "a_daemon_inside_a_kill_on_close_job_dies_with_the_job",
        a_daemon_inside_a_kill_on_close_job_dies_with_the_job,
    ),
    (
        "a_shadow_is_correct_after_a_disconnect_at_every_point",
        a_shadow_is_correct_after_a_disconnect_at_every_point,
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
        "two_thousand_connect_subscribe_disconnect_cycles_leak_nothing",
        two_thousand_connect_subscribe_disconnect_cycles_leak_nothing,
    ),
    (
        "a_never_reading_subscriber_and_a_garbage_sender_do_not_delay_a_good_client",
        a_never_reading_subscriber_and_a_garbage_sender_do_not_delay_a_good_client,
    ),
    ("idle_cost_with_one_connected_client", idle_cost_with_one_connected_client),
    (
        "version_skew_is_refused_with_a_usable_error_or_negotiated_down",
        version_skew_is_refused_with_a_usable_error_or_negotiated_down,
    ),
];

fn main() {
    runner::main(SCENARIOS)
}

// --- helpers -----------------------------------------------------------------------------------

/// A number for the work-package report.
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

fn toy_info(client: &Client, toy: ResourceId) -> anyhow::Result<pb::ToyInfo> {
    client
        .toy_list()?
        .into_iter()
        .find(|info| info.resource_id == toy.to_bytes())
        .with_context(|| format!("the daemon does not list toy resource {toy}"))
}

fn client_count(client: &Client) -> anyhow::Result<u32> {
    Ok(client.daemon_status()?.client_count)
}

/// Advances the counter `count` times and returns the last sequence number.
fn bump(client: &Client, toy: ResourceId, count: u64) -> anyhow::Result<u64> {
    let mut last = 0;
    for _ in 0..count {
        last = client.toy_bump(toy)?;
    }
    Ok(last)
}

/// Requires the shadow to equal the daemon's own state of the resource.
fn same_as_daemon(client: &Client, shadow: &ToyShadow, what: &str) -> anyhow::Result<()> {
    let info = toy_info(client, shadow.toy())?;
    ensure!(
        (shadow.seq(), shadow.value()) == (info.last_seq, info.value),
        "{what}: the shadow is at seq {} value {}, the daemon at seq {} value {}",
        shadow.seq(),
        shadow.value(),
        info.last_seq,
        info.value
    );
    Ok(())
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

/// Text of two daemon log lines that `consoled::log_message` does not export (contract change
/// request in the WP report). If the daemon's wording changes, the check for
/// [`LOG_SLOW_CLIENT`] fails loudly; the check that [`LOG_CONNECTION_REFUSED`] is *absent*
/// would pass silently, which is why the soak's proof that nothing was refused is what the
/// clients themselves saw, with the log as a second witness only.
const LOG_CONNECTION_REFUSED: &str = "connection refused: the limit is reached";
const LOG_SLOW_CLIENT: &str = "it does not keep up with its event stream";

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

// --- 1. Two clients, one resource ----------------------------------------------------------------

/// Two client *processes* bump one resource at the same time. Both shadows, the test's own
/// shadow, and the daemon end at the same sequence number and value, and no stream has a gap
/// or a duplicate (spec §14.1 "two clients see consistent state").
///
/// Processes: the daemon and both clients are children of the test, killed and reaped through
/// their `Child` handles by guards.
fn two_client_processes_agree_on_one_resource() -> anyhow::Result<()> {
    const BUMPS: u64 = 500;
    DaemonHarness::start_tagged("two")?.run(|daemon| {
        let observer = daemon.client(CLI)?;
        let events = observer.events();
        let toy = observer.toy_create(0)?;
        let mut shadow = ToyShadow::new(toy);
        shadow.subscribe(&observer)?;

        // Each process subscribes, waits at the gate, bumps, and then follows the stream to
        // the end. Its shadow refuses a gap, a duplicate, and a value that does not follow.
        let script =
            ClientScript::new().connect().toy(toy).subscribe().gate().bump(BUMPS).until(2 * BUMPS);
        let mut first = daemon.client_process(&script)?;
        let mut second = daemon.client_process(&script)?;
        first.expect("subscribed", STEP)?;
        second.expect("subscribed", STEP)?;
        ensure!(client_count(&observer)? == 3, "both client processes are connected");
        first.go()?;
        second.go()?;

        let mut finished = Vec::new();
        for process in [&mut first, &mut second] {
            let bumped = process.expect("bumped", STEP)?.num("last")?;
            let reached = process.expect("reached", STEP)?;
            ensure!(
                (reached.num("seq")?, reached.num("value")?, reached.num("applied")?)
                    == (2 * BUMPS, 2 * BUMPS, 2 * BUMPS),
                "a client process ended at {:?}",
                reached.text
            );
            process.finish()?;
            finished.push(bumped);
        }

        shadow.pump_until(&events, 2 * BUMPS, STEP)?;
        ensure!(shadow.drain(&events, QUIET)? == 0, "more events than bumps");
        ensure!(shadow.applied() == 2 * BUMPS);
        same_as_daemon(&observer, &shadow, "after both processes finished")?;
        eventually("both client processes are gone from the daemon's count", || {
            client_count(&observer).is_ok_and(|count| count == 1)
        })?;
        measure(&format!(
            "two-clients: {} bumps from 2 processes; each process's own last bump got seq {} and \
             {} (both above {BUMPS} means the bumps interleaved); 3 shadows and the daemon agree \
             on seq {} value {}",
            2 * BUMPS,
            finished[0],
            finished[1],
            shadow.seq(),
            shadow.value()
        ));
        Ok(())
    })
}

// --- 2. Graceful exit and hard kill ----------------------------------------------------------------

/// A client process that exits in good order or is hard-killed (`TerminateProcess` /
/// `SIGKILL`), while subscribed and while requests are in flight, takes nothing with it: the
/// daemon keeps serving, the resources keep advancing, and the client count returns to what
/// it was (spec §4.5 invariant: "losing a client connection MUST NOT terminate a resource").
///
/// Processes: the daemon and every client are children of the test; guards kill and reap them
/// through their `Child` handles. The "flood" client is additionally bounded to 30 s of life.
fn clients_that_exit_or_are_killed_change_nothing_in_the_daemon() -> anyhow::Result<()> {
    const PIPELINED: u32 = 1000;
    DaemonHarness::start_tagged("leave")?.run(|daemon| {
        let daemon_pid = daemon.daemon_pid().context("the daemon is a child")?;
        let observer = daemon.client(CLI)?;
        // One resource advances by itself, one only on request.
        let ticking = observer.toy_create(20)?;
        let counted = observer.toy_create(0)?;
        let events = observer.events();
        let mut shadow = ToyShadow::new(counted);
        shadow.subscribe(&observer)?;
        let baseline = client_count(&observer)?;
        ensure!(baseline == 1);

        let unchanged = |what: &str| -> anyhow::Result<()> {
            eventually(&format!("the client count returns to {baseline} after {what}"), || {
                client_count(&observer).is_ok_and(|count| count == baseline)
            })?;
            let status = observer.daemon_status()?;
            ensure!(
                (status.pid, status.live_resource_count) == (daemon_pid, 2),
                "after {what}: {status:?}"
            );
            let before = toy_info(&observer, ticking)?.last_seq;
            eventually(&format!("the self-ticking resource advances after {what}"), || {
                toy_info(&observer, ticking).is_ok_and(|info| info.last_seq >= before + 3)
            })?;
            ensure!(observer.ping(7)? == 7);
            Ok(())
        };

        // (a) Exits in good order while subscribed.
        let script = ClientScript::new().connect().toy(ticking).subscribe().until(5);
        let mut client = daemon.client_process(&script)?;
        client.expect("reached", STEP)?;
        client.finish()?;
        unchanged("a subscribed client exited")?;

        // (b) Hard-killed while subscribed and receiving.
        let script = ClientScript::new().connect().toy(ticking).subscribe().watch();
        let mut client = daemon.client_process(&script)?;
        client.expect("applied", STEP)?;
        ensure!(client_count(&observer)? == baseline + 1);
        client.kill()?;
        unchanged("a subscribed client was killed")?;

        // (c) Exits in good order with every request still in flight: it writes its requests
        // and leaves without reading one reply.
        let script = ClientScript::new().toy(counted).step(Step::RawPipeline { count: PIPELINED });
        let mut client = daemon.client_process(&script)?;
        client.expect("pipelined", STEP)?;
        let status = client.wait_exit(STEP).context("the pipelining client did not exit")?;
        ensure!(status.success(), "the pipelining client exited with {status}");
        unchanged("a client exited with requests in flight")?;
        // Its connection is closed, so none of its requests is still being handled. However
        // many were, the observer saw each of them exactly once.
        let info = toy_info(&observer, counted)?;
        ensure!(info.last_seq <= u64::from(PIPELINED), "{info:?}");
        shadow.pump_until(&events, info.last_seq, STEP)?;
        ensure!(shadow.drain(&events, QUIET)? == 0);
        same_as_daemon(&observer, &shadow, "after a client left with requests in flight")?;
        let handled = info.last_seq;

        // (d) Hard-killed with a request in flight: it sends requests without a pause.
        let script = ClientScript::new()
            .connect()
            .toy(counted)
            .step(Step::Flood)
            .lifetime(Duration::from_secs(30));
        let mut client = daemon.client_process(&script)?;
        client.expect("flooding", STEP)?;
        shadow.pump_until(&events, handled + 200, STEP)?;
        client.kill()?;
        unchanged("a client was killed with a request in flight")?;
        let info = toy_info(&observer, counted)?;
        shadow.pump_until(&events, info.last_seq, STEP)?;
        ensure!(shadow.drain(&events, QUIET)? == 0);
        same_as_daemon(&observer, &shadow, "after a client was killed with a request in flight")?;

        // The resource the dead clients were using is as usable as before.
        let next = observer.toy_bump(counted)?;
        ensure!(next == info.last_seq + 1);
        shadow.pump_until(&events, next, STEP)?;
        same_as_daemon(&observer, &shadow, "at the end")?;
        measure(&format!(
            "client-loss: graceful exit and hard kill, subscribed and with requests in flight: \
             client count back to {baseline} each time, daemon pid {daemon_pid} unchanged, 2 \
             resources alive; {handled} of {PIPELINED} pipelined requests were handled before \
             the exiting client's connection closed; the observer's stream had no gap over {} \
             events",
            shadow.applied()
        ));
        Ok(())
    })
}

// --- 3. Teardown of the launcher's job / process group ---------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Teardown {
    /// One kill-on-close job without breakaway around the launcher (Windows).
    Job,
    /// Two such jobs, nested, around the launcher (Windows).
    NestedJobs,
    /// `SIGHUP`, then `SIGKILL`, to the launcher's process group (Linux, macOS).
    ProcessGroup,
}

/// Spec §6.8: the daemon is "never inside a job the GUI or its launcher could close"; "if
/// breakaway is refused, the GUI starts the daemon through a per-user scheduled task
/// registered by the installer", and never through WMI; §20 risk "Daemon killed by launcher
/// job teardown on Windows".
///
/// A launcher process is put into a job object the test creates (kill-on-close, **no**
/// breakaway) before it does anything. Inside, it tries to autostart the daemon. The start
/// is refused with `SpawnError::BreakawayRefused` and the launcher's connect fails; from
/// outside, no daemon serves the channel, the instance lock is free, and no daemon logged
/// that it listens. (The scheduled task needs the installer and is not part of this test.)
///
/// Processes: the launcher is a child of the test (guard: `Child` handle) and the only
/// process the test assigns to its job; the job is created and owned by the test. The
/// launcher ends by itself after its failed step; closing the job ends it otherwise.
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

/// The Unix counterpart: the launcher leads a process group of its own, and the end of its
/// terminal session is played by `SIGHUP` followed by `SIGKILL` to that group. The daemon
/// leads its own session (spec §6.8) and must not notice. Compile-checked on this machine.
fn the_daemon_survives_hangup_and_kill_of_its_launchers_process_group() -> anyhow::Result<()> {
    launcher_teardown(Teardown::ProcessGroup)
}

/// The control for the scenarios above: what they would see if the daemon were *not*
/// detached. A daemon that is a member of a kill-on-close job dies when the job is closed,
/// and its resources with it. This is the failure the detached start prevents (spec §19).
///
/// Processes: the daemon is a child of the test and the only process the test assigns to
/// its job; the guard reaps it through the `Child` handle.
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
        let toy = client.toy_create(20)?;
        let mut shadow = ToyShadow::new(toy);
        shadow.subscribe(&client)?;
        shadow.pump_until(&events, 3, STEP)?;

        job.close();
        let code = daemon.wait_exit(STEP).context("a daemon inside the closed job survived")?;
        expect_disconnected(&events)?;
        ensure!(matches!(daemon.client_no_autostart(CLI), Err(ClientError::NotRunning)));
        measure(&format!(
            "job-control: a consoled that is a member of a kill-on-close job ended with the \
             job (exit code {code}) and took its resource with it"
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
                      counterpart of the job-object scenario (compile-checked, pending CI)",
                );
                return Ok(());
            }
            "hup"
        }
        Teardown::Job | Teardown::NestedJobs => {
            let wanted = if kind == Teardown::Job { 1 } else { 2 };
            for _ in 0..wanted {
                match os::Job::kill_on_close() {
                    Ok(job) => jobs.push(job),
                    Err(OsError::Unsupported(why)) => {
                        skip(why);
                        return Ok(());
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            if kind == Teardown::Job { "job" } else { "jobs" }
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
            .create(20)
            .subscribe()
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
        if !jobs.is_empty() {
            return refused_inside_jobs(daemon, &mut launcher, jobs, kind);
        }

        // The launcher's own bound for starting the daemon, and a little for reporting it.
        let connected =
            launcher.expect("connected", AUTOSTART_CONNECT_TIMEOUT + Duration::from_secs(10))?;
        let daemon_pid = u32::try_from(connected.num("daemon_pid")?)?;
        let method = connected.field("method").unwrap_or("none").to_owned();
        ensure!(method != "none", "the launcher found a daemon instead of starting one");
        ensure!(is_detached(&method), "the daemon was not started detached: {method} (spec §6.8)");
        let toy = launcher.expect("created", STEP)?.toy()?;

        // Where a process's identity can be proven, the test takes a handle to the daemon and
        // looks at its job membership through it.
        let mut in_any_job = None;
        if os::HAS_PROCESS_HANDLES {
            daemon.adopt_daemon(daemon_pid)?;
            let process = daemon.adopted().context("the daemon was adopted")?;
            let any = os::in_any_job(process)?;
            ensure!(!any, "a detached daemon must be in no job at all");
            in_any_job = Some(any);
        }

        let mut last = (0, 0);
        while last.0 < 5 {
            let applied = launcher.expect("applied", STEP)?;
            last = (applied.num("seq")?, applied.num("value")?);
        }

        // The teardown. The test never kills the launcher itself.
        os::hang_up_and_kill_group(launcher.child())?;
        let status = launcher
            .wait_exit(STEP)
            .context("the launcher survived the teardown of its process group")?;
        // What it still reported before it died. Its output ends, so nothing that outlives it
        // holds its pipe.
        for line in launcher.rest(STEP).context("the launcher's output did not end")? {
            match line.kind.as_str() {
                "applied" => last = (line.num("seq")?, line.num("value")?),
                // It was following its resource when it died: it neither lost its connection
                // nor finished its script. (The exit code does not tell: Windows ends the
                // members of a closed job with code 0.)
                other => bail!("the launcher was not simply killed: it reported {other:?}"),
            }
        }

        // From outside.
        if os::HAS_PROCESS_HANDLES {
            ensure!(daemon.daemon_running(), "the daemon died with its launcher");
        }
        let client = daemon
            .client_no_autostart(CLI)
            .context("no daemon serves the channel after the launcher's teardown")?;
        ensure!(client.daemon().pid == daemon_pid, "another daemon serves the channel");
        eventually("the daemon has forgotten the dead launcher's connection", || {
            client_count(&client).is_ok_and(|count| count == 1)
        })?;
        ensure!(client.daemon_status()?.live_resource_count == 1, "the resource is gone");
        eventually("the resource advances beyond what the dead client saw", || {
            toy_info(&client, toy).is_ok_and(|info| info.last_seq >= last.0 + 5)
        })?;

        // A new client takes over exactly where the dead one stopped.
        let events = client.events();
        let mut shadow = ToyShadow::at(toy, last.0, last.1);
        let response = shadow.subscribe(&client)?;
        ensure!(!response.snapshot && response.resume_seq == last.0, "{response:?}");
        shadow.pump_until(&events, last.0 + 25, STEP)?;

        measure(&format!(
            "launcher-teardown {kind:?}: spawn method {method}; daemon pid {daemon_pid} in any \
             job: {}; launcher autostart connect {} ms; launcher ended with {status}; the dead \
             client's last seq was {}; a new client resumed at seq {} without a snapshot and \
             applied {} events without a gap",
            in_any_job.map_or_else(|| "n/a".to_owned(), |any| any.to_string()),
            connected.field("ms").unwrap_or("?"),
            last.0,
            response.resume_seq,
            shadow.applied()
        ));

        drop(events);
        drop(client);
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

// --- 4. Reconnect matrix ---------------------------------------------------------------------------

/// Spec §6.5 "Reliability": "A reconnecting client sends its last sequence number and
/// receives the deltas since then, or a windowed snapshot if the delta log has been pruned."
/// One shadow lives across connections that end before the subscription, in the middle of a
/// replay, in the middle of a live stream, and while nothing flows; then with a position
/// older than the log, and with a position from a previous daemon life. It must equal the
/// daemon's state every time.
///
/// Processes: the daemon is a child of the test (guard: `Child` handle); it is hard-killed
/// once through that handle and started again as a child.
fn a_shadow_is_correct_after_a_disconnect_at_every_point() -> anyhow::Result<()> {
    DaemonHarness::start_tagged("recon")?.run(|daemon| {
        // Bumps and lists; never subscribes.
        let driver = daemon.client(CLI)?;
        let toy = driver.toy_create(0)?;
        let mut shadow = ToyShadow::new(toy);
        bump(&driver, toy, 40)?;

        // Before the subscription: connected, shaken hands, gone.
        {
            let client = daemon.client(CLI)?;
            let _events = client.events();
            ensure!(client.ping(1)? == 1);
        }
        let last = bump(&driver, toy, 10)?;
        {
            let client = daemon.client(CLI)?;
            let events = client.events();
            let response = shadow.subscribe(&client)?;
            ensure!(!response.snapshot && response.resume_seq == 0, "{response:?}");
            shadow.pump_until(&events, last, STEP)?;
            ensure!(shadow.drain(&events, QUIET)? == 0);
        }
        same_as_daemon(&driver, &shadow, "after a disconnect before the subscription")?;

        // During the replay: 900 events are due, 100 are read, then the connection is gone.
        let last = bump(&driver, toy, 900)?;
        {
            let mut raw = RawClient::connect(daemon.channel())?;
            raw.handshake(CLIENT_SUPPORTED)?;
            let asked = shadow.seq();
            let request = raw.send(Request::ToySubscribe(pb::ToySubscribeRequest {
                resource_id: toy.to_bytes().to_vec(),
                last_seq: asked,
            }))?;
            let Reply::ToySubscribe(response) = raw.reply(request, STEP)? else {
                bail!("the subscription was not answered with a subscription reply")
            };
            ensure!(!response.snapshot, "{response:?}");
            shadow.subscribed(asked, &response)?;
            for _ in 0..100 {
                shadow.apply_event(&raw.toy_event(STEP)?)?;
            }
        }
        ensure!(shadow.seq() == 150);
        {
            let client = daemon.client(CLI)?;
            let events = client.events();
            let response = shadow.subscribe(&client)?;
            ensure!(!response.snapshot && response.resume_seq == 150, "{response:?}");
            shadow.pump_until(&events, last, STEP)?;
            ensure!(shadow.drain(&events, QUIET)? == 0);
        }
        same_as_daemon(&driver, &shadow, "after a disconnect during the replay")?;

        // Mid-stream: events are flowing when the connection ends, and keep being produced
        // while nobody listens.
        let ticking = driver.toy_create(10)?;
        let mut live = ToyShadow::new(ticking);
        {
            let client = daemon.client(CLI)?;
            let events = client.events();
            live.subscribe(&client)?;
            live.pump_until(&events, 20, STEP)?;
        }
        let left_at = live.seq();
        eventually("the resource advances while nobody is subscribed", || {
            toy_info(&driver, ticking).is_ok_and(|info| info.last_seq >= left_at + 30)
        })?;
        {
            let client = daemon.client(CLI)?;
            let events = client.events();
            let response = live.subscribe(&client)?;
            ensure!(!response.snapshot && response.resume_seq == left_at, "{response:?}");
            // The missed events, then live ones, as one unbroken stream.
            live.pump_until(&events, left_at + 60, STEP)?;
            // Equal to the daemon at one point in time: the shadow is never ahead of it, so
            // it passes through the position the daemon reports now.
            let info = toy_info(&driver, ticking)?;
            live.pump_until(&events, info.last_seq, STEP)?;
            ensure!((live.seq(), live.value()) == (info.last_seq, info.value), "{live:?} {info:?}");
        }
        driver.toy_destroy(ticking)?;

        // While idle: caught up, nothing flowing, gone, back.
        {
            let client = daemon.client(CLI)?;
            let events = client.events();
            shadow.subscribe(&client)?;
            ensure!(shadow.drain(&events, QUIET)? == 0);
        }
        {
            let client = daemon.client(CLI)?;
            let events = client.events();
            let response = shadow.subscribe(&client)?;
            ensure!(!response.snapshot && response.resume_seq == shadow.seq(), "{response:?}");
            ensure!(
                shadow.drain(&events, QUIET)? == 0,
                "events were replayed to a shadow that had missed nothing"
            );
            let next = bump(&driver, toy, 1)?;
            shadow.pump_until(&events, next, STEP)?;
        }
        same_as_daemon(&driver, &shadow, "after a disconnect while idle")?;

        // Older than the log. The log keeps `capacity` events: a shadow exactly that far
        // behind is still replayed to, one event further behind it gets a snapshot.
        let capacity = consoled::hub::Limits::default().toy_log_capacity as u64;
        let old = shadow.clone();
        let last = bump(&driver, toy, capacity)?;
        {
            let mut at_the_edge = old.clone();
            let client = daemon.client(CLI)?;
            let events = client.events();
            let response = at_the_edge.subscribe(&client)?;
            ensure!(
                !response.snapshot,
                "a shadow {capacity} events behind must still get a replay: {response:?}"
            );
            at_the_edge.pump_until(&events, last, STEP)?;
            ensure!(at_the_edge.applied() - old.applied() == capacity);
            same_as_daemon(&driver, &at_the_edge, "after a replay of the whole log")?;
        }
        let last = bump(&driver, toy, 1)?;
        {
            let mut pruned = old.clone();
            let client = daemon.client(CLI)?;
            let events = client.events();
            let response = pruned.subscribe(&client)?;
            ensure!(
                response.snapshot && (response.resume_seq, response.snapshot_value) == (last, last),
                "a shadow whose position was pruned must get a snapshot of the present: \
                 {response:?}"
            );
            ensure!(pruned.drain(&events, QUIET)? == 0, "events were sent after a snapshot");
            let next = bump(&driver, toy, 1)?;
            pruned.pump_until(&events, next, STEP)?;
            ensure!(pruned.snapshots() == 1);
            same_as_daemon(&driver, &pruned, "after a snapshot")?;
            shadow = pruned;
        }

        // From a previous daemon life: the daemon crashes and a new one serves the channel.
        let first_life = (daemon.daemon_pid(), shadow.clone());
        let last_words = driver.events();
        daemon.kill_daemon()?;
        expect_disconnected(&last_words)?;
        ensure!(matches!(driver.ping(1), Err(ClientError::Disconnected)));
        let driver = daemon.restart()?;
        ensure!(daemon.daemon_pid() != first_life.0);
        ensure!(driver.toy_list()?.is_empty(), "toy resources do not outlive their daemon");
        // The resource the shadow followed does not exist in this life: a typed answer.
        match driver.toy_subscribe(toy, first_life.1.seq()) {
            Err(ClientError::Remote(error)) if error.code == pb::ErrorCode::NotFound => {}
            other => bail!("subscribing to a resource of a previous daemon life: {other:?}"),
        }
        // A position from the earlier life that is beyond anything this daemon has issued:
        // nothing the shadow holds can be trusted, so its state is replaced.
        let reborn = driver.toy_create(0)?;
        bump(&driver, reborn, 3)?;
        let mut stale = ToyShadow::at(reborn, first_life.1.seq(), first_life.1.value());
        let events = driver.events();
        let response = stale.subscribe(&driver)?;
        ensure!(
            response.snapshot && (response.resume_seq, response.snapshot_value) == (3, 3),
            "a position from a previous daemon life must be answered with a snapshot: \
             {response:?}"
        );
        let next = driver.toy_bump(reborn)?;
        stale.pump_until(&events, next, STEP)?;
        same_as_daemon(&driver, &stale, "with a position from a previous daemon life")?;

        measure(&format!(
            "reconnect-matrix: before subscribe, during replay (100 of 900 read), mid-stream, \
             idle, log edge ({capacity} behind: replay; {} behind: snapshot), previous daemon \
             life (old resource: NOT_FOUND; stale position {} on a new resource: snapshot): the \
             shadow equalled the daemon in every case",
            capacity + 1,
            first_life.1.seq()
        ));
        Ok(())
    })
}

// --- 5. Daemon crash and restart -------------------------------------------------------------------

/// A hard-killed daemon: its clients learn that the connection ended, and the next `connect`
/// with autostart brings up a new daemon on the same channel; nothing the dead daemon left
/// behind (endpoint, instance lock) blocks the start (spec §6.7 "Start and discovery").
/// The time from `connect` to a usable connection is reported; M-05 (indicative only).
///
/// Processes: the first daemon and the watching client are children of the test (guards:
/// `Child` handles); the first daemon is hard-killed through its handle. The second daemon is
/// autostarted and detached. To hard-kill it too, the test first opens the process by the
/// PID the client reported and proves **through that handle** that it runs the `consoled`
/// binary under test and was created after the test recorded the first daemon's death; only
/// then is it terminated, through the same handle. The third daemon is stopped by `DaemonStop
/// { force }` over its channel, and the instance lock must be free afterwards; all detached
/// daemons run with a 20 s idle exit as a second net.
fn a_crashed_daemon_is_replaced_by_the_next_connect() -> anyhow::Result<()> {
    DaemonHarness::start_tagged("crash")?.run(|daemon| {
        let first_pid = daemon.daemon_pid().context("the daemon is a child")?;
        let client = daemon.client(CLI)?;
        let events = client.events();
        let toy = client.toy_create(20)?;
        let mut shadow = ToyShadow::new(toy);
        shadow.subscribe(&client)?;
        shadow.pump_until(&events, 3, STEP)?;
        let script = ClientScript::new().connect().toy(toy).subscribe().watch();
        let mut watcher = daemon.client_process(&script)?;
        watcher.expect("applied", STEP)?;

        // The first life ends in a crash.
        daemon.kill_daemon()?;
        let reason = expect_disconnected(&events)?;
        ensure!(reason != DisconnectReason::Local, "{reason:?}");
        ensure!(matches!(client.ping(1), Err(ClientError::Disconnected)));
        ensure!(matches!(client.toy_bump(toy), Err(ClientError::Disconnected)));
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
        let second_pid = second.daemon().pid;
        ensure!(second_pid != first_pid);
        ensure!(second.ping(2)? == 2);
        ensure!(second.toy_list()?.is_empty(), "toy resources do not outlive their daemon");

        // M-05 (indicative): reconnect to the running daemon, from connect to the first reply.
        let options = daemon.options_no_autostart(CLI);
        let mut reconnects = Vec::new();
        for _ in 0..50 {
            let begun = Instant::now();
            let again = Client::connect(&options)?;
            again.toy_list()?;
            reconnects.push(begun.elapsed());
        }
        let reconnect = spread(&mut reconnects);

        // The second life, a detached daemon that holds a live resource, crashes too.
        let mut lives = BTreeSet::from([first_pid, second_pid]);
        let mut second_cold_start = None;
        // The life that is stopped by request at the end.
        let mut last_pid = second_pid;
        if os::HAS_PROCESS_HANDLES {
            daemon.adopt_daemon(second_pid)?;
            let events = second.events();
            second.toy_create(20)?;
            daemon.kill_daemon()?;
            let reason = expect_disconnected(&events)?;
            ensure!(reason != DisconnectReason::Local, "{reason:?}");

            let begun = Instant::now();
            let third = daemon.client(CLI)?;
            second_cold_start = Some(begun.elapsed());
            ensure!(third.spawned().is_some(), "the connect did not start a daemon");
            ensure!(lives.insert(third.daemon().pid), "a dead daemon's PID serves again");
            ensure!(third.ping(3)? == 3);
            // Pinned while this connection proves the ID, so that `stop` sees it exit with 0.
            last_pid = third.daemon().pid;
            daemon.adopt_daemon(last_pid)?;
        } else {
            skip(
                "hard-killing a detached daemon needs a process handle to prove its identity; \
                  this platform has none, so only the directly started daemon was crashed",
            );
        }
        drop(second);

        // Stopped by request; the instance lock must be free afterwards.
        daemon.stop()?;
        let log = daemon.log();
        ensure!(
            pids_that_logged(&log, log_message::LISTENING) == lives,
            "every life must have served exactly its own turn: {lives:?}\n{log}"
        );
        ensure!(count_lines(&log, log_message::LISTENING) == lives.len(), "{log}");
        ensure!(
            count_lines(&log, log_message::ENDPOINT_IN_USE) == 0,
            "a new daemon found the dead daemon's endpoint held:\n{log}"
        );
        // A clean stop is the daemon's own "stopped" line, not exit code 0 alone. The last
        // life wrote it, for the reason "requested"; the lives that crashed wrote none.
        ensure!(
            logged_stop_by_request(&log, last_pid),
            "the last daemon (pid {last_pid}) did not log that it stopped by request:\n{log}"
        );
        ensure!(
            pids_that_logged(&log, log_message::STOPPED) == BTreeSet::from([last_pid]),
            "a crashed daemon logged a clean stop:\n{log}"
        );
        measure(&format!(
            "crash-restart: autostart method {}; connect-to-ready after a crash {} ms (child \
             daemon killed){}; reconnect to the running daemon, connect to first reply, 50 \
             samples: {reconnect} (M-05 budget p95 < 300 ms; indicative, dev profile, machine \
             shared)",
            spawned.method,
            millis(cold_start),
            second_cold_start.map_or_else(String::new, |time| format!(
                " and {} ms (detached daemon killed through a verified handle)",
                millis(time)
            )),
        ));
        Ok(())
    })
}

// --- 6. Single instance under pressure -------------------------------------------------------------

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

/// Spec §6.7 "Single instance": sixteen `consoled` processes are started on one channel at
/// the same moment. Exactly one serves; the other fifteen exit with code 3 (another daemon
/// holds the lock); none exits with code 4 (endpoint held); nothing is left running.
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
        ensure!(client.daemon().pid == server_pid, "a process other than the survivor serves");
        ensure!(client.ping(16)? == 16);
        ensure!(client.daemon_status()?.client_count == 1);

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
        client.daemon_stop(false)?;
        let all_gone = wait_until(STEP, || look(&mut children, &mut codes) == DAEMONS);
        ensure!(all_gone, "the serving daemon did not exit after the stop request: {codes:?}");
        ensure!(codes[serving[0]] == Some(i32::from(exit_code::OK)), "{codes:?}");
        ensure!(daemon.lock_is_free(), "the instance lock is still held");
        ensure!(matches!(daemon.client_no_autostart(CLI), Err(ClientError::NotRunning)));
        measure(&format!(
            "single-instance: {DAEMONS} consoled processes started at once on one channel: 1 \
             served (pid {server_pid}, exit 0 after the stop request), {} exited with code 3, 0 \
             with code 4, 0 left running",
            losers.len()
        ));
        Ok(())
    })
}

// --- 7. Idle exit and restart ----------------------------------------------------------------------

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
/// slowest legitimate path is: the client starts a daemon that finds the old one still
/// holding the instance lock and gives up, and starts another one 3 s later
/// (`console_client`'s `RESTART_AFTER`). That fits several times over.
/// The client's own timeout is 30 s (`AUTOSTART_CONNECT_TIMEOUT`), so a meeting that takes
/// longer than this bound is reported as too slow, not as a hang.
const MEETING_BOUND: Duration = Duration::from_secs(15);

/// One channel, one client at a time: it leaves, comes back one idle period later, and must
/// be served, by the old daemon or by one it starts.
///
/// Processes: every daemon here is autostarted and detached, with `--idle-exit-secs 1` and no
/// resources, so each leaves by itself one second after its last client. The harness also
/// stops the last one by request and requires the instance lock to be free.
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
        let mut pid = client.daemon().pid;
        for round in 0..rounds {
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
            let nonce = round as u64;
            ensure!(client.ping(nonce)? == nonce);
            let restarted = client.daemon().pid != pid;
            if restarted {
                // Nobody else uses this channel: a new daemon can only be this client's.
                ensure!(client.spawned().is_some(), "a new daemon appeared from nowhere");
            }
            pid = client.daemon().pid;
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

/// Spec §6.7: the daemon "exits by itself after 10 minutes with no sessions and no clients".
/// With `--idle-exit-secs 1` it exits with code 0 when nothing is attached, and a client
/// that arrives at the deadline is either served by it or finds it gone and starts a new
/// one. It never fails, never hangs, and is connected within [`MEETING_BOUND`] (15 s). The
/// race is run 50 times.
///
/// Processes: the daemon of the first part is a child of the test (guard: `Child` handle).
/// The daemons of the race are detached; see [`race_chain`].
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
        let again = daemon.restart()?;
        ensure!(again.ping(1)? == 1);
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

// --- The third net ---------------------------------------------------------------------------------

/// A detached daemon survives the test that started it; when that test process is itself
/// killed, no guard runs. The harness leaves a marker per channel for that case, and the next
/// run (or `it-client sweep`) asks the leftover daemon to stop over its own channel.
///
/// A helper plays the killed test: it autostarts a daemon through a harness of its own and
/// is then hard-killed. Afterwards one sweep must leave the channel without a daemon, and
/// the daemon must have logged that it stopped by request (and exited with code 0), well
/// before its idle exit would have ended it.
///
/// Processes: the helper is a child of the test (guard: `Child` handle; it also ends itself
/// after 60 s). The daemon is detached, holds no resource, and has a 20 s idle exit; it is
/// stopped by the sweep's `DaemonStop { force }`. The test pins it, proves its identity
/// through the pin, and uses the handle only to see it exit.
///
/// Files: the daemon's data directory belongs to this test, not to the helper that dies, and
/// is removed on every exit path.
fn a_daemon_left_behind_by_a_killed_test_process_is_swept() -> anyhow::Result<()> {
    let dir = tempfile::tempdir().context("temporary data directory")?;
    let root = dir.path().to_path_buf();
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
    let daemon_pid = u32::try_from(report.num("daemon_pid")?)?;
    let options = ClientOptions::new(channel.clone(), CLI);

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
    let log_file = Dirs::under_root(root, &channel).logs.join(consoled::logging::LOG_FILE_NAME);
    let log = || {
        std::fs::read(&log_file)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    };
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
        "sweep: a daemon (pid {daemon_pid}) left behind by a killed test process was stopped by \
         request {} ms after the kill ({sweep:?})",
        millis(took)
    ));
    Ok(())
}

// --- 8. Soak ---------------------------------------------------------------------------------------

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

/// 2,000 connect → handshake → subscribe → replay → disconnect cycles from four client
/// processes against one daemon. The brief allows 120 s; the scenario's own budget is 60 s,
/// below the 120 s at which nextest ends a test, so that an overrun fails with this
/// scenario's message. Afterwards the daemon's handle count, thread count, and working set
/// are back within stated margins of the baseline, and no connection was refused (the
/// documented limit is 256 at a time; at most five are open).
///
/// The margins, and exactly what each one detects over the 2,000 cycles (a check trips when
/// the value after the soak is *more than* the margin above the baseline):
///
/// * handles +3: trips at +4, that is a leak of one handle per 500 cycles or more. A leak of
///   one handle per connection would be +2,000.
/// * threads +2: trips at +3, that is a leak of one thread per 667 cycles or more. The
///   allowance is for runtime helper threads that are started lazily.
/// * working set +1,024 KiB: trips above that. A leak of 1 KiB per cycle is +2,000 KiB and
///   trips. Without any leak the working set grew by 172 to 288 KiB in eight runs (pages
///   touched for the first time), so a leak below about 0.37 KiB per cycle can stay inside
///   the margin: this check finds per-connection leaks, not small ones.
///
/// In those eight runs the handle and thread counts did not change at all.
///
/// Processes: the daemon and the helpers are children of the test (guards: `Child` handles);
/// each helper is also bounded to 90 s of life.
fn two_thousand_connect_subscribe_disconnect_cycles_leak_nothing() -> anyhow::Result<()> {
    const PROCESSES: u32 = 4;
    const CYCLES: u32 = 500;
    const WARM_UP: u32 = 50;
    const REPLAY: u64 = 16;
    const BUDGET: Duration = Duration::from_secs(60);
    const HANDLE_MARGIN: u32 = 3;
    const THREAD_MARGIN: u32 = 2;
    const WORKING_SET_MARGIN: u64 = 1024 * 1024;

    DaemonHarness::start_tagged("soak")?.run(|daemon| {
        let observer = daemon.client(CLI)?;
        let toy = observer.toy_create(0)?;
        bump(&observer, toy, REPLAY)?;
        let cycles = |count: u32| {
            ClientScript::new()
                .gate()
                .toy(toy)
                .step(Step::Cycle { count, replay: REPLAY })
                .lifetime(Duration::from_secs(90))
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
            count_lines(&daemon.log(), LOG_CONNECTION_REFUSED) == 0,
            "the daemon logged a refused connection"
        );
        eventually("the soak's connections are gone", || {
            client_count(&observer).is_ok_and(|count| count == 1)
        })?;
        // The daemon is as usable as before.
        ensure!(observer.toy_bump(toy)? == REPLAY + 1);
        ensure!(observer.daemon_status()?.live_resource_count == 1);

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
            "soak: {total} cycles (connect, handshake, subscribe, replay of {REPLAY} events, \
             disconnect) from {PROCESSES} processes in {} ms ({:.0} cycles/s; slowest process \
             {slowest_ms} ms); refused 0; daemon baseline after {WARM_UP} warm-up cycles: \
             {baseline}; after the soak: {after}; margins: handles +{HANDLE_MARGIN}, threads \
             +{THREAD_MARGIN}, working set +{} KiB",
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

// --- 9. Slow and hostile clients -------------------------------------------------------------------

/// Bumps `count` times and returns how long each took from the request to the reply, with
/// the event applied in between (the daemon sends the event before the reply).
fn round_trips(
    client: &Client,
    shadow: &mut ToyShadow,
    events: &Receiver<ClientEvent>,
    count: usize,
) -> anyhow::Result<Vec<Duration>> {
    let mut samples = Vec::with_capacity(count);
    for _ in 0..count {
        let sent = Instant::now();
        let seq = client.toy_bump(shadow.toy())?;
        shadow.pump_until(events, seq, STEP)?;
        samples.push(sent.elapsed());
    }
    Ok(samples)
}

/// Spec §6.4 (bounded queues), §13.2 (protocol validation): a subscriber in another process
/// that never reads, plus a process that keeps sending garbage, do not hold up a
/// well-behaved client. Stated bounds for the good client's round trip (request, event,
/// reply) while the two are at work: the 95th percentile stays below 50 ms (alone it is about
/// 0.1 ms, with the offenders about 0.25 ms; the bound leaves room for a busy machine and
/// still catches a daemon that serves the good client only between the offenders' turns),
/// and no single round trip takes 2 s (the guard against a hang). No request is lost.
///
/// Processes: the daemon and both offenders are children of the test (guards: `Child`
/// handles). The never-reading one is bounded to 60 s of life and killed through its handle;
/// the garbage sender makes a fixed number of connections and exits by itself.
fn a_never_reading_subscriber_and_a_garbage_sender_do_not_delay_a_good_client() -> anyhow::Result<()>
{
    const P95_BOUND: Duration = Duration::from_millis(50);
    const HANG_BOUND: Duration = Duration::from_secs(2);
    const GARBAGE_ROUNDS: u32 = 1500;
    DaemonHarness::start_tagged("hostile")?.run(|daemon| {
        let good = daemon.client(CLI)?;
        let events = good.events();
        let toy = good.toy_create(0)?;
        let mut shadow = ToyShadow::new(toy);
        shadow.subscribe(&good)?;
        let mut alone = round_trips(&good, &mut shadow, &events, 500)?;

        let script =
            ClientScript::new().toy(toy).step(Step::RawUnread).lifetime(Duration::from_secs(60));
        let mut slow = daemon.client_process(&script)?;
        slow.expect("unread", STEP)?;
        eventually("the never-reading subscriber is a client", || {
            client_count(&good).is_ok_and(|count| count == 2)
        })?;
        let script = ClientScript::new().gate().step(Step::Garbage { rounds: GARBAGE_ROUNDS });
        let mut hostile = daemon.client_process(&script)?;
        hostile.go()?;

        // Keep the resource busy until the daemon has given up on the never-reading
        // subscriber (its pipe fills, then its queue) and the garbage sender is through.
        let mut samples = Vec::new();
        let mut garbage = None;
        loop {
            ensure!(samples.len() < 200_000, "the never-reading subscriber was never disconnected");
            samples.extend(round_trips(&good, &mut shadow, &events, 200)?);
            if garbage.is_none() {
                garbage = hostile.poll("garbage")?;
            }
            if garbage.is_some() && client_count(&good)? == 1 {
                break;
            }
        }
        let garbage = garbage.context("the garbage sender reported")?;
        ensure!(
            garbage.num("closed")? == u64::from(GARBAGE_ROUNDS),
            "not every offending connection was closed with a typed error: {:?}",
            garbage.text
        );
        hostile.finish()?;
        // The never-reading process is still there, holding a connection the daemon has
        // already dropped.
        slow.kill()?;

        let events_while_slow = samples.len();
        let (alone_spread, slow_spread) = (spread(&mut alone), spread(&mut samples));
        let (p95, worst) = (percentile(&samples, 950), percentile(&samples, 1000));
        measure(&format!(
            "slow-and-hostile: good client's round trip (request, event, reply) alone, 500 \
             samples: {alone_spread}; with a never-reading subscriber process and a garbage \
             process ({GARBAGE_ROUNDS} offending connections), {events_while_slow} samples: \
             {slow_spread}; bounds: p95 < {} ms, max < {} ms",
            millis(P95_BOUND),
            millis(HANG_BOUND)
        ));
        ensure!(
            p95 < P95_BOUND,
            "the good client was slowed down: p95 {p95:?} with the offenders at work ({slow_spread})"
        );
        ensure!(worst < HANG_BOUND, "the good client was held up for {worst:?}");

        // No request was lost: every bump was answered with its sequence number and its
        // event arrived (`round_trips`), and there were exactly as many events as bumps.
        let sent = (alone.len() + samples.len()) as u64;
        ensure!(shadow.drain(&events, QUIET)? == 0);
        ensure!(
            (shadow.seq(), shadow.applied()) == (sent, sent),
            "{sent} requests were sent, but the stream ended at seq {} after {} events",
            shadow.seq(),
            shadow.applied()
        );

        // Only the offenders' own connections were affected.
        let status = good.daemon_status()?;
        ensure!((status.client_count, status.live_resource_count) == (1, 1), "{status:?}");
        same_as_daemon(&good, &shadow, "after the offenders are gone")?;
        ensure!(
            daemon.log().contains(LOG_SLOW_CLIENT),
            "the daemon did not log why it disconnected the never-reading subscriber"
        );
        Ok(())
    })
}

// --- 10. Idle cost ---------------------------------------------------------------------------------

/// The environment variable that sets the length of the idle window in seconds.
const IDLE_WINDOW_ENV: &str = "CONSOLE_IT_IDLE_WINDOW_SECS";

/// The idle window without that variable. Short, so that this measurement does not dominate
/// the suite; `CONSOLE_IT_IDLE_WINDOW_SECS=60` gives the window of the Milestone 0 evidence.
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

/// Spec §2.4 M-07 (indicative): a daemon with one connected, silent client. The window is
/// 15 s by default and `CONSOLE_IT_IDLE_WINDOW_SECS` seconds when that is set (60 for the
/// Milestone 0 evidence). The CPU time and CPU cycles the daemon used are reported.
///
/// The hard check: at most 250 ms of CPU time per 60 s of window, scaled with the window
/// (62.5 ms for 15 s). That is about twice the M-07 daemon budget (0.2% of one core is 120 ms
/// per 60 s); the factor leaves room for the 15.6 ms step in which Windows accounts CPU time.
/// A daemon that polls or spins is far above it.
///
/// The number of context switches or timer wake-ups is not reported: it is only obtainable
/// by listing every thread of every process on the machine, which this harness does not do.
///
/// Processes: the daemon is a child of the test (guard: `Child` handle).
fn idle_cost_with_one_connected_client() -> anyhow::Result<()> {
    /// CPU time allowed per 60 s of idle window.
    const CPU_PER_MINUTE: Duration = Duration::from_millis(250);
    let window = idle_window()?;
    let cpu_bound = CPU_PER_MINUTE.mul_f64(window.as_secs_f64() / 60.0);
    DaemonHarness::start_tagged("m07")?.run(|daemon| {
        let client = daemon.client(CLI)?;
        ensure!(client.ping(1)? == 1);
        // Start-up work is over before the window opens.
        std::thread::sleep(Duration::from_secs(2));
        let before = daemon.stats().context("the daemon is a child")?;
        // The measurement window, not a synchronisation.
        std::thread::sleep(window);
        let after = daemon.stats().context("the daemon is a child")?;
        ensure!(daemon.daemon_running(), "the daemon exited with a client connected");
        ensure!(client.ping(2)? == 2);
        ensure!(client.daemon_status()?.client_count == 1);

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
            "idle-cost (M-07, indicative; dev profile, machine shared): daemon with 1 idle \
             connected client for {} s: CPU time delta {} ms ({:.4}% of one core; M-07 daemon \
             budget 0.2%; this scenario's bound {} ms), CPU cycles delta {}; threads {} -> {}, \
             handles {} -> {}, working set {} -> {} KiB; context switches: not measured (not \
             obtainable through a held handle)",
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

// --- 11. Version skew ------------------------------------------------------------------------------

/// Spec §6.5 "Handshake", §6.7 "Version skew": a client that offers only a higher protocol
/// major is refused with `INCOMPATIBLE_VERSION` and an error that says what each side
/// speaks; a client with a higher minor negotiates down to the daemon's and works.
///
/// Processes: the daemon is a child of the test (guard: `Child` handle).
fn version_skew_is_refused_with_a_usable_error_or_negotiated_down() -> anyhow::Result<()> {
    DaemonHarness::start_tagged("skew")?.run(|daemon| {
        let bystander = daemon.client(CLI)?;
        let future_major = ProtocolVersion::new(CURRENT.major + 1, 0);
        let future_minor = ProtocolVersion::new(CURRENT.major, CURRENT.minor + 7);

        // Only a higher major.
        let mut raw = RawClient::connect(daemon.channel())?;
        let request = raw.send_hello(&[future_major])?;
        let Reply::Error(error) = raw.reply(request, STEP)? else {
            bail!("a Hello with only an unknown major was not answered with an error")
        };
        let error = RemoteError::from(error);
        ensure!(error.code == pb::ErrorCode::IncompatibleVersion, "{error}");
        // Usable: it names the majors of both sides, so the user can be told which side to
        // update.
        ensure!(
            error.message.contains(&format!("[{}]", CURRENT.major))
                && error.message.contains(&format!("[{}]", future_major.major)),
            "the error does not say what each side speaks: {error}"
        );
        ensure!(raw.recv(STEP) == Received::Closed, "the refused connection stays open");
        ensure!(client_count(&bystander)? == 1, "the refused client is counted");

        // A higher minor: negotiated down, and everything works.
        let mut raw = RawClient::connect(daemon.channel())?;
        let ack = raw.handshake(&[future_minor])?;
        ensure!(ack.negotiated == Some(CURRENT.into()), "{ack:?}");
        ensure!(check_ack(&ack, &[future_minor])? == CURRENT);
        ensure!(ack.daemon_pid == daemon.daemon_pid().unwrap_or_default());
        let request = raw.send(Request::Ping(pb::PingRequest { nonce: 99 }))?;
        ensure!(raw.reply(request, STEP)? == Reply::Ping(pb::PingResponse { nonce: 99 }));
        let request = raw.send(Request::ToyCreate(pb::ToyCreateRequest { tick_interval_ms: 0 }))?;
        let Reply::ToyCreate(created) = raw.reply(request, STEP)? else {
            bail!("the newer client could not create a resource")
        };
        let toy = ResourceId::from_bytes(&created.resource_id)?;
        let resource_id = created.resource_id;
        let mut shadow = ToyShadow::new(toy);
        let request = raw.send(Request::ToySubscribe(pb::ToySubscribeRequest {
            resource_id: resource_id.clone(),
            last_seq: 0,
        }))?;
        let Reply::ToySubscribe(response) = raw.reply(request, STEP)? else {
            bail!("the newer client could not subscribe")
        };
        shadow.subscribed(0, &response)?;
        for expected in 1..=3 {
            let request = raw
                .send(Request::ToyBump(pb::ToyBumpRequest { resource_id: resource_id.clone() }))?;
            // The event first, then the reply.
            shadow.apply_event(&raw.toy_event(STEP)?)?;
            ensure!(
                raw.reply(request, STEP)? == Reply::ToyBump(pb::ToyBumpResponse { seq: expected })
            );
        }
        same_as_daemon(&bystander, &shadow, "for the client with a newer minor")?;
        drop(raw);

        // Both a future major and the current one: the common major wins.
        let mut raw = RawClient::connect(daemon.channel())?;
        let ack = raw.handshake(&[future_major, future_minor])?;
        ensure!(ack.negotiated == Some(CURRENT.into()), "{ack:?}");
        drop(raw);

        eventually("the skewed clients are gone", || {
            client_count(&bystander).is_ok_and(|count| count == 1)
        })?;
        ensure!(bystander.ping(5)? == 5);
        measure(&format!(
            "version-skew: Hello with only major {} -> INCOMPATIBLE_VERSION ({:?}) and a close; \
             Hello with {future_minor} -> negotiated {CURRENT}, ping, create, subscribe, and 3 \
             bumps worked",
            future_major.major, error.message
        ));
        Ok(())
    })
}
