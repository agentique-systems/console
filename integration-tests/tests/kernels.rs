//! Kernel sessions through the daemon and real session hosts (spec §3.6, §3.10, §4.2, §6.6,
//! §6.7, §10.4; Scenario A, and Scenario C's invariant: a client that goes away ends nothing).
//!
//! Every scenario seeds the store of a daemon on a channel of its own, starts that daemon as
//! a child of the test, drives it through `console-client`, and reads the store back after the
//! daemon has stopped. Kernels are Raw-level runs of the helper executable
//! (`it-client kernel ...`), so they behave the same on every platform.
//!
//! **Processes.** The daemon is a child of the test. Session hosts are started by it, detached
//! (spec §6.3); a scenario ends their kernels through the daemon, and requires that no host is
//! registered afterwards. A scenario that fails half-way kills its daemon through its `Child`
//! handle and ends the hosts that are still registered through their own endpoints
//! (`notebook::HostsGuard`). On Windows a test inside cargo's job cannot start hosts detached;
//! the scenarios then print a visible `SKIP` (run them with `remote run --direct-nextest`).

use anyhow::{Context, anyhow, ensure};
use console_domain::document::{CellKind, SystemNotice};
use console_domain::ids::SurfaceId;
use console_domain::kernel::{KernelExit, KernelLevel, KernelState, LaunchSpec};
use console_domain::output::OutputSource;
use console_domain::run::RunStatus;
use console_integration_tests::harness::{DaemonHarness, STEP, wait_until};
use console_integration_tests::notebook::{
    Answer, HostsGuard, Request, Seeded, call, host_refused, kernel_sessions, raw_kernel, refused,
    seed, start_kernel, store_root, stored_document, stored_lines, wait_kernel,
};
use console_integration_tests::runner::{self, Scenario};
use console_integration_tests::script::ClientScript;
use console_protocol::client::pb;
use console_protocol::common::handshake::ClientKind;
use console_protocol::common::{ErrorCode, WireId, pb as common_pb};

fn main() {
    let scenarios: &[Scenario] = &[
        ("a_raw_kernel_runs_to_its_end_and_its_output_is_stored", raw_kernel_output),
        ("clients_that_go_away_leave_the_kernel_running", clients_go_away),
        ("end_and_restart_end_a_kernel_and_start_a_new_session", end_and_restart),
        ("a_stop_without_force_is_refused_while_kernels_live", stop_with_kernels),
        ("an_interrupt_reaches_the_running_program", interrupt),
        ("the_first_gui_client_gets_a_default_workspace_and_kernel", first_run),
        ("a_restarted_daemon_reconnects_to_its_hosts_and_loses_no_line", daemon_restart),
        ("an_operation_repeated_to_the_next_daemon_gets_its_first_answer", durable_operation),
        ("sessions_that_print_at_once_lose_and_reorder_no_line_across_a_kill", concurrent_floods),
    ];
    runner::main(scenarios)
}

/// Runs `body` against a daemon whose store holds a surface of a profile with `launch`. Afterwards
/// no session host may be left registered; one that is (a failed scenario) is ended.
fn with_notebook(
    tag: &str,
    launch: LaunchSpec,
    body: impl FnOnce(&mut DaemonHarness, &Seeded) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut harness = DaemonHarness::without_daemon(tag)?;
    let seeded = seed(&harness, launch)?;
    let hosts = HostsGuard::new(&harness);
    let result = body(&mut harness, &seeded);
    let log = harness.log_tail();
    if harness.daemon_running() {
        // A scenario that failed before it stopped its daemon.
        let _ = harness.kill_daemon();
    }
    let left = hosts.end_all();
    result.map_err(|error| anyhow!("{error:#}\n{log}"))?;
    ensure!(left == 0, "{left} session host(s) were left running\n{log}");
    Ok(())
}

fn surface_bytes(surface: SurfaceId) -> Vec<u8> {
    surface.to_wire()
}

/// The lines a kernel printed, without the blank rows a terminal may add.
fn printed(lines: Vec<String>) -> Vec<String> {
    lines
        .into_iter()
        .map(|line| line.trim_end().to_owned())
        .filter(|line| !line.is_empty())
        .collect()
}

/// Spec §4.2, §6.6: a Raw-level kernel is one run, which ends with its kernel; its output is
/// stored line by line (spec §7.4 kind 2, §10.2) and its status is Unknown (spec §3.4).
fn raw_kernel_output() -> anyhow::Result<()> {
    const LINES: u64 = 200;
    let launch = raw_kernel(&["print", &LINES.to_string(), "3"])?;
    with_notebook("rawout", launch, |harness, seeded| {
        let client = harness.restart()?;
        let info = start_kernel(&client, seeded.surface)?;
        ensure!(info.state == KernelState::Starting, "{:?}", info.state);
        ensure!(info.surface == seeded.surface);
        let ended = wait_kernel(&client, info.id, "final", KernelState::is_final)?;
        if host_refused(harness, &ended, "a_raw_kernel_runs_to_its_end")? {
            return harness.stop();
        }
        ensure!(ended.state == KernelState::Ended(KernelExit::Code(3)), "{:?}", ended.state);
        let status = client.daemon_status()?;
        ensure!(status.kernel_sessions == 0, "no kernel session is live: {status:?}");
        drop(client);
        harness.stop()?;

        let document = stored_document(harness, seeded.document)?;
        let runs: Vec<_> = document.runs().cloned().collect();
        ensure!(runs.len() == 1, "{runs:?}");
        let run = &runs[0];
        ensure!(run.kernel_session == info.id && run.submitted_text.is_empty());
        ensure!(run.execution_number == Some(1), "{run:?}");
        ensure!(run.status == RunStatus::Unknown, "{run:?}");
        let lines = stored_lines(harness, OutputSource::Run(run.id))?;
        ensure!(
            run.output.lines == lines.len() as u64,
            "{:?} for {} lines",
            run.output,
            lines.len()
        );
        let expected: Vec<String> = (0..LINES).map(|n| format!("line {n}")).collect();
        ensure!(printed(lines) == expected, "the run's lines are the kernel's output, in order");
        Ok(())
    })
}

/// Spec §3.10 invariant: losing a client connection, also a crash of the client, ends no
/// kernel session; §6.7: `end_kernel` ends it (gracefully, then forcibly).
fn clients_go_away() -> anyhow::Result<()> {
    with_notebook("gone", raw_kernel(&["wait"])?, |harness, seeded| {
        let client = harness.restart()?;
        let info = start_kernel(&client, seeded.surface)?;
        let running = wait_kernel(&client, info.id, "busy", |s| {
            matches!(s, KernelState::Busy(_)) || s.is_final()
        })?;
        if host_refused(harness, &running, "clients_that_go_away")? {
            return harness.stop();
        }
        let KernelState::Busy(run) = running.state else {
            anyhow::bail!("the kernel is {:?}", running.state);
        };
        // A client process that is killed while connected (a GUI crash), and one that leaves
        // in good order; then this test's own client goes too.
        let mut crashed =
            harness.client_process(&ClientScript::new().connect().status(1).watch())?;
        crashed.expect("status", STEP)?;
        crashed.kill()?;
        let mut leaving = harness.client_process(&ClientScript::new().connect().status(2))?;
        leaving.finish()?;
        drop(client);

        let client = harness.client(ClientKind::Cli)?;
        let still = kernel_sessions(&client)?.into_iter().find(|i| i.id == info.id);
        ensure!(
            still.as_ref().map(|i| i.state) == Some(KernelState::Busy(run)),
            "the kernel kept running: {still:?}"
        );
        ensure!(client.daemon_status()?.kernel_sessions == 1);

        let end = Request::EndKernel(pb::EndKernel { kernel_session: info.id.to_wire() });
        ensure!(matches!(call(&client, end)?, Answer::Done(_)));
        let ended = wait_kernel(&client, info.id, "ended", KernelState::is_final)?;
        ensure!(matches!(ended.state, KernelState::Ended(_)), "{:?}", ended.state);
        ensure!(
            wait_until(STEP, || client.daemon_status().is_ok_and(|s| s.kernel_sessions == 0)),
            "the session is not counted any more"
        );
        drop(client);
        harness.stop()?;
        let document = stored_document(harness, seeded.document)?;
        let stored = document.run(run).context("the run is stored")?;
        ensure!(stored.status == RunStatus::Unknown && stored.ended_at.is_some(), "{stored:?}");
        Ok(())
    })
}

/// Spec §3.10 "Restart kernel": the same surface gets a new kernel session, a `System` cell
/// "Kernel restarted", and execution numbers from 1 again; a Raw kernel takes no command
/// (spec §4.2).
fn end_and_restart() -> anyhow::Result<()> {
    with_notebook("restart", raw_kernel(&["wait"])?, |harness, seeded| {
        let client = harness.restart()?;
        let first = start_kernel(&client, seeded.surface)?;
        let running = wait_kernel(&client, first.id, "busy", |s| {
            matches!(s, KernelState::Busy(_)) || s.is_final()
        })?;
        if host_refused(harness, &running, "end_and_restart")? {
            return harness.stop();
        }
        // A Raw-level kernel's session is one run: commands are refused.
        let submit = Request::SubmitCommand(pb::SubmitCommand {
            document: seeded.document.to_wire(),
            text: "echo no".into(),
        });
        ensure!(refused(&client, submit)? == ErrorCode::Busy);
        // A second start while one is live is refused.
        let again = Request::StartKernel(pb::StartKernel {
            surface: surface_bytes(seeded.surface),
            size: None,
            cwd: None,
        });
        ensure!(refused(&client, again)? == ErrorCode::Busy);

        let restart = Request::RestartKernel(pb::RestartKernel {
            surface: surface_bytes(seeded.surface),
            size: Some(common_pb::TerminalSize { cols: 100, rows: 30 }),
        });
        let Answer::KernelSession(second) = call(&client, restart)? else {
            anyhow::bail!("expected a kernel session");
        };
        let second = console_domain::kernel::KernelSessionInfo::try_from(second)?;
        ensure!(second.id != first.id, "a restarted kernel is a new kernel session");
        ensure!(second.surface == seeded.surface);
        let old = wait_kernel(&client, first.id, "ended", KernelState::is_final)?;
        ensure!(matches!(old.state, KernelState::Ended(_)), "{:?}", old.state);
        let new = wait_kernel(&client, second.id, "busy", |s| matches!(s, KernelState::Busy(_)))?;
        ensure!(new.size.cols() == 100);
        drop(client);
        harness.stop()?;

        let document = stored_document(harness, seeded.document)?;
        let runs: Vec<_> = document.runs().cloned().collect();
        ensure!(runs.len() == 2, "{runs:?}");
        for (run, kernel) in runs.iter().zip([first.id, second.id]) {
            ensure!(run.kernel_session == kernel && run.execution_number == Some(1), "{run:?}");
        }
        let restarted = document.cells().iter().any(|cell| {
            matches!(cell.kind, CellKind::System(SystemNotice::KernelRestarted { kernel_session }) if kernel_session == second.id)
        });
        ensure!(restarted, "a \"Kernel restarted\" cell for the new session");
        Ok(())
    })
}

/// Spec §6.1, §3.10: `stop_daemon` without `force` is refused while kernel sessions are live;
/// with `force` they end (spec §6.7) before the daemon exits, and their hosts with them.
fn stop_with_kernels() -> anyhow::Result<()> {
    with_notebook("stopk", raw_kernel(&["wait"])?, |harness, seeded| {
        let client = harness.restart()?;
        let info = start_kernel(&client, seeded.surface)?;
        let running = wait_kernel(&client, info.id, "busy", |s| {
            matches!(s, KernelState::Busy(_)) || s.is_final()
        })?;
        if host_refused(harness, &running, "a_stop_without_force")? {
            return harness.stop();
        }
        match client.stop_daemon(false) {
            Err(console_client::ClientError::Remote(error)) => {
                ensure!(error.code == ErrorCode::Busy, "{error:?}");
            }
            other => anyhow::bail!("expected BUSY, got {other:?}"),
        }
        ensure!(harness.daemon_running(), "the daemon keeps serving");
        let stopping = client.stop_daemon(true)?;
        ensure!(stopping.ending_kernels == vec![info.id.to_wire()], "{stopping:?}");
        drop(client);
        let code = harness.wait_exit(STEP)?;
        ensure!(code == 0, "exit code {code}");
        let store =
            console_store::Store::open(&console_integration_tests::notebook::store_root(harness))?;
        let record = store
            .kernel_sessions()?
            .into_iter()
            .find(|record| record.info.id == info.id)
            .context("the kernel session is stored")?;
        ensure!(record.info.state.is_final() && record.ended_at.is_some(), "{record:?}");
        Ok(())
    })
}

/// Spec §3.10 "Interrupt", §6.7: `interrupt_run` sends Ctrl-C to the run's program, which ends
/// it here (the helper has no handler); a run that is not running is refused.
fn interrupt() -> anyhow::Result<()> {
    with_notebook("intr", raw_kernel(&["wait"])?, |harness, seeded| {
        let client = harness.restart()?;
        let info = start_kernel(&client, seeded.surface)?;
        let running = wait_kernel(&client, info.id, "busy", |s| {
            matches!(s, KernelState::Busy(_)) || s.is_final()
        })?;
        if host_refused(harness, &running, "an_interrupt_reaches_the_running_program")? {
            return harness.stop();
        }
        let KernelState::Busy(run) = running.state else {
            anyhow::bail!("the kernel is {:?}", running.state);
        };
        let interrupt = |run: Vec<u8>| {
            Request::InterruptRun(pb::InterruptRun { document: seeded.document.to_wire(), run })
        };
        ensure!(
            refused(&client, interrupt(console_domain::ids::RunId::new().to_wire()))?
                == ErrorCode::NotFound
        );
        // The program may not have installed its terminal yet when the kernel is launched:
        // interrupt until it has ended.
        let ended = wait_until(STEP, || {
            let _ = client.request(interrupt(run.to_wire()));
            std::thread::sleep(std::time::Duration::from_millis(200));
            kernel_sessions(&client)
                .is_ok_and(|all| all.iter().any(|i| i.id == info.id && i.state.is_final()))
        });
        ensure!(ended, "the interrupt ended the program");
        drop(client);
        harness.stop()
    })
}

/// Spec Scenario A: the first GUI client of a fresh install finds a default workspace and view
/// with one notebook surface whose kernel was started from the default profile.
fn first_run() -> anyhow::Result<()> {
    let mut harness = DaemonHarness::without_daemon("first")?;
    let hosts = HostsGuard::new(&harness);
    let result = (|| -> anyhow::Result<()> {
        let cli = harness.restart()?;
        let list = || Request::ListWorkspaces(pb::ListWorkspaces { after: Vec::new(), limit: 0 });
        let Answer::Workspaces(none) = call(&cli, list())? else { anyhow::bail!("workspaces") };
        ensure!(none.workspaces.is_empty(), "a CLI client creates nothing");

        let gui = harness.client(ClientKind::Gui)?;
        let mut workspaces = Vec::new();
        ensure!(
            wait_until(STEP, || {
                workspaces = match call(&gui, list()) {
                    Ok(Answer::Workspaces(page)) => page.workspaces,
                    _ => Vec::new(),
                };
                !workspaces.is_empty()
            }),
            "the first run created no workspace"
        );
        ensure!(workspaces.len() == 1);
        let workspace = &workspaces[0];
        let views = Request::ListViews(pb::ListViews {
            workspace: workspace.id.clone(),
            after: Vec::new(),
            limit: 0,
        });
        let Answer::Views(views) = call(&gui, views)? else { anyhow::bail!("views") };
        ensure!(views.views.len() == 1, "{views:?}");
        let surfaces = Request::ListSurfaces(pb::ListSurfaces { after: Vec::new(), limit: 0 });
        let Answer::Surfaces(surfaces) = call(&gui, surfaces)? else { anyhow::bail!("surfaces") };
        ensure!(surfaces.surfaces.len() == 1, "{surfaces:?}");
        let surface = &surfaces.surfaces[0];
        ensure!(!surface.kernel.is_empty(), "the surface's kernel was started");
        let kernels = kernel_sessions(&gui)?;
        ensure!(kernels.len() == 1 && kernels[0].id.to_wire() == surface.kernel, "{kernels:?}");
        // The default kernel comes up: a Full or Prompt kernel says `Hello` (Idle), a Raw one
        // runs its one run. A cold PowerShell on a busy builder may take a while.
        let mut kernel = kernels[0].clone();
        wait_until(std::time::Duration::from_secs(60), || {
            if let Ok(all) = kernel_sessions(&gui)
                && let Some(now) = all.into_iter().find(|k| k.id == kernel.id)
            {
                kernel = now;
            }
            kernel.state != KernelState::Starting
        });
        if host_refused(&harness, &kernel, "the_first_gui_client")? {
            drop((cli, gui));
            return harness.stop();
        }
        let expected = if kernel.launch.level == KernelLevel::Raw {
            matches!(kernel.state, KernelState::Busy(_))
        } else {
            kernel.state == KernelState::Idle && kernel.level == kernel.launch.level
        };
        ensure!(expected, "the default kernel did not come up: {kernel:?}");
        let profiles = Request::ListProfiles(pb::ListProfiles { after: Vec::new(), limit: 0 });
        let Answer::Profiles(profiles) = call(&gui, profiles)? else { anyhow::bail!("profiles") };
        ensure!(!profiles.profiles.is_empty());
        println!(
            "first run: {} profile(s); the default kernel is {:?}",
            profiles.profiles.len(),
            kernel.state
        );
        drop((cli, gui));
        harness.stop()
    })();
    let log = harness.log_tail();
    if harness.daemon_running() {
        let _ = harness.kill_daemon();
    }
    hosts.end_all();
    result.map_err(|error| anyhow!("{error:#}\n{log}"))
}

/// Spec §10.4: "the new daemon reads the store, finds registered session hosts, and
/// reconnects". The daemon is killed while its kernel prints; the kernel prints the rest and
/// exits while no daemon runs; the next daemon reconnects to the host, which resends what the
/// store does not hold. Every line is stored once, and the session ends as its kernel did.
fn daemon_restart() -> anyhow::Result<()> {
    const LINES: u64 = 400;
    let dir = tempfile::tempdir()?;
    let gate = dir.path().join("gate");
    let gate_arg = gate.to_str().context("a UTF-8 temporary path")?.to_owned();
    let launch = raw_kernel(&["print-gated", &LINES.to_string(), &gate_arg, "5"])?;
    with_notebook("reconn", launch, |harness, seeded| {
        let client = harness.restart()?;
        let info = start_kernel(&client, seeded.surface)?;
        let running = wait_kernel(&client, info.id, "busy", |s| {
            matches!(s, KernelState::Busy(_)) || s.is_final()
        })?;
        if host_refused(harness, &running, "a_restarted_daemon_reconnects")? {
            return harness.stop();
        }
        let KernelState::Busy(run) = running.state else {
            anyhow::bail!("the kernel is {:?}", running.state);
        };
        drop(client);
        harness.kill_daemon()?;
        // The kernel prints the rest and exits while no daemon runs.
        std::fs::write(&gate, b"go")?;
        let client = harness.restart()?;
        let ended = wait_kernel(&client, info.id, "final", KernelState::is_final)?;
        ensure!(ended.state == KernelState::Ended(KernelExit::Code(5)), "{:?}", ended.state);
        drop(client);
        harness.stop()?;

        let lines = printed(stored_lines(harness, OutputSource::Run(run))?);
        let expected: Vec<String> = (0..LINES).map(|n| format!("line {n}")).collect();
        ensure!(lines == expected, "stored lines: {} of {LINES}: {:?}", lines.len(), lines.first());
        let doc = stored_document(harness, seeded.document)?;
        let stored = doc.run(run).context("the run is stored")?;
        ensure!(stored.status == RunStatus::Unknown, "{:?}", stored.status);
        ensure!(
            !doc.cells()
                .iter()
                .any(|c| matches!(c.kind, CellKind::System(SystemNotice::SessionEnded { .. }))),
            "the session was not lost"
        );
        Ok(())
    })
}

/// ADR-118, ADR-114, spec §7.4, §10.2, §10.4: four sessions print at once through the daemon,
/// and the daemon is killed while all four are in flight (each has some of its lines stored and
/// not all); the next daemon reconnects to every host. Each session's lines are stored once each
/// and in order: whatever thread runs it, one host task hands its host's messages over in
/// order, and nothing is acknowledged (so dropped by its host) before it is durable. The
/// daemon's threads are those of the platform (ADR-118): two workers on Windows, one thread
/// elsewhere.
fn concurrent_floods() -> anyhow::Result<()> {
    use console_domain::ids::{DocumentId, ViewId};
    use console_domain::workspace::{LayoutNode, Pane, Surface, View};
    use console_integration_tests::follower::Follower;
    use console_store::Store;

    const SESSIONS: usize = 4;
    // Each kernel waits at the gate after its first `BEFORE` lines, so that all four go on
    // together, though their hosts start one after another; the rest takes seconds with four
    // at once in a debug build.
    const LINES: u64 = 100_000;
    const BEFORE: u64 = 5_000;
    let dir = tempfile::tempdir()?;
    let gate = dir.path().join("gate");
    let gate_arg = gate.to_str().context("a UTF-8 temporary path")?.to_owned();
    let (count_arg, before_arg) = (LINES.to_string(), BEFORE.to_string());
    let launch = raw_kernel(&["print-gated", &count_arg, &gate_arg, "5", &before_arg])?;
    with_notebook("floods", launch, |harness, seeded| {
        // Three more surfaces of the same profile, each in a view of its own.
        let mut surfaces = vec![seeded.surface];
        let mut documents = vec![seeded.document];
        {
            let mut store =
                Store::open(&store_root(harness)).context("open the store to seed it")?;
            let mut txn = store.begin()?;
            for n in 1..SESSIONS {
                let document = DocumentId::new();
                let surface =
                    Surface::new(SurfaceId::new(), format!("Flood {n}"), document, seeded.profile)?;
                let view = View::new(
                    ViewId::new(),
                    seeded.workspace,
                    format!("Flood {n}"),
                    Some(LayoutNode::single(Pane::new(surface.id))),
                )?;
                txn.insert_surface(&surface)?;
                txn.insert_view(&view)?;
                surfaces.push(surface.id);
                documents.push(document);
            }
            txn.commit()?;
        }
        let client = harness.restart()?;
        let infos = surfaces
            .iter()
            .map(|surface| start_kernel(&client, *surface))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut runs = Vec::new();
        for info in &infos {
            let running = wait_kernel(&client, info.id, "busy", |s| {
                matches!(s, KernelState::Busy(_)) || s.is_final()
            })?;
            if host_refused(harness, &running, "sessions_that_print_at_once")? {
                return harness.stop();
            }
            let KernelState::Busy(run) = running.state else {
                anyhow::bail!("the kernel is {:?}", running.state);
            };
            runs.push(run);
        }
        // Each kernel prints its first lines, then waits for the gate. Once they are stored, the
        // gate opens, all four go on, and the daemon is killed once each has gone well past the
        // gate, as replicas of the documents see it (deltas come as the daemon takes the lines
        // in, before they are stored).
        let mut followers = documents
            .iter()
            .map(|&document| {
                let mut follower = Follower::new(harness.client(ClientKind::Cli)?);
                follower.subscribe(document)?;
                Ok(follower)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        for (follower, &run) in followers.iter_mut().zip(&runs) {
            // The last rows stay on the live screen until more output pushes them out.
            follower.until("lines before the gate", 3 * STEP, |f| {
                f.run(run).is_some_and(|r| r.output.lines > 0)
            })?;
        }
        // The store makes them durable within its flush interval, so the kill finds some of
        // each run's lines stored.
        std::thread::sleep(3 * console_store::output::FLUSH_INTERVAL);
        std::fs::write(&gate, b"go")?;
        for (follower, &run) in followers.iter_mut().zip(&runs) {
            follower.until("the flood past the gate", 3 * STEP, |f| {
                f.run(run).is_some_and(|r| r.output.lines > 2 * BEFORE)
            })?;
        }
        let seen: Vec<u64> = followers
            .iter()
            .zip(&runs)
            .map(|(follower, &run)| follower.run(run).map_or(0, |r| r.output.lines))
            .collect();
        drop(followers);
        drop(client);
        harness.kill_daemon()?;
        // At the kill all four were in flight: some of each one's lines stored, not all.
        {
            let store = Store::open(&store_root(harness)).context("open the store at the kill")?;
            let stored = runs
                .iter()
                .map(|run| Ok(store.output_size(OutputSource::Run(*run))?.lines))
                .collect::<anyhow::Result<Vec<u64>>>()?;
            ensure!(
                stored.iter().all(|&lines| lines > 0 && lines < LINES),
                "lines stored at the kill, of {LINES} each: {stored:?} (seen before it: {seen:?})"
            );
        }
        let client = harness.restart()?;
        for info in &infos {
            let ended = wait_kernel(&client, info.id, "final", KernelState::is_final)?;
            ensure!(ended.state == KernelState::Ended(KernelExit::Code(5)), "{:?}", ended.state);
        }
        drop(client);
        harness.stop()?;

        for run in runs {
            let lines = printed(stored_lines(harness, OutputSource::Run(run))?);
            let first_wrong =
                lines.iter().enumerate().position(|(n, got)| *got != format!("line {n}"));
            ensure!(
                u64::try_from(lines.len()).is_ok_and(|n| n == LINES) && first_wrong.is_none(),
                "run {run}: {} stored lines of {LINES}, the first out of place at {first_wrong:?}",
                lines.len()
            );
        }
        Ok(())
    })
}

/// Spec §7.5, ADR-112: the answer to a change is recorded with it, so a repeat of its operation
/// ID sent to the next daemon gets the same answer and is not carried out again; the same ID on
/// another kind of request is refused.
fn durable_operation() -> anyhow::Result<()> {
    use console_integration_tests::raw::RawClient;
    use console_protocol::client::CURRENT;
    with_notebook("durop", raw_kernel(&["wait"])?, |harness, seeded| {
        let operation = console_protocol::client::OperationId::new().to_bytes();
        let before = stored_surface_revision(harness, seeded.surface)?;
        let rename = Request::RenameSurface(pb::RenameSurface {
            surface: surface_bytes(seeded.surface),
            expected_revision: before,
            title: "renamed once".into(),
        });
        let ask = |harness: &DaemonHarness, request: Request| -> anyhow::Result<Answer> {
            let mut raw = RawClient::connect(harness.channel())?;
            raw.handshake(&[CURRENT])?;
            let id = raw.send_with_operation(request, &operation)?;
            raw.reply(id, STEP)
        };
        drop(harness.restart()?);
        let first = ask(harness, rename.clone())?;
        ensure!(matches!(first, Answer::Surface(_)), "{first:?}");
        harness.stop()?;

        drop(harness.restart()?);
        // Carried out again, it would be refused: its expected revision is stale now.
        let again = ask(harness, rename)?;
        ensure!(again == first, "{again:?} after {first:?}");
        let other = Request::StopDaemon(pb::StopDaemon { force: false, hand_over: false });
        match ask(harness, other)? {
            Answer::Error(error) => {
                let error = console_protocol::common::RemoteError::from(error);
                ensure!(error.code == ErrorCode::Unsupported, "{error:?}");
            }
            reply => anyhow::bail!("expected UNSUPPORTED, got {reply:?}"),
        }
        harness.stop()?;
        ensure!(
            stored_surface_revision(harness, seeded.surface)? == before + 1,
            "renamed exactly once"
        );
        Ok(())
    })
}

/// The revision of a surface as the store holds it while no daemon runs.
fn stored_surface_revision(harness: &DaemonHarness, surface: SurfaceId) -> anyhow::Result<u64> {
    let store =
        console_store::Store::open(&console_integration_tests::notebook::store_root(harness))?;
    let found = store.surfaces()?.into_iter().find(|s| s.id == surface).context("the surface")?;
    Ok(found.revision)
}
