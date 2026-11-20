//! Full-level kernel sessions through the daemon and real session hosts: the machine's default
//! shell (PowerShell on Windows, bash elsewhere) with its integration (spec §3.6, §3.10, §4.2,
//! §4.5, §6.6, §10.4).
//!
//! Every scenario seeds the store of a daemon on a channel of its own with the default profile
//! as `profile_of` makes it (the first run's), starts the daemon as a child of the test, drives
//! it through `console-client`, and reads the store back after the daemon has stopped.
//!
//! **Until the session engine of M1-02 is merged**, hosts serve Raw-level kernels only and
//! refuse a Full launch (`notebook::RAW_ONLY_HOST` in the host's log): the scenarios then
//! print a visible `SKIP`. On Windows a test inside cargo's job cannot start hosts detached;
//! run them with `remote run --direct-nextest`.

use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use console_domain::document::{CellKind, Document, SystemNotice};
use console_domain::ids::{DocumentId, KernelSessionId, RunId};
use console_domain::kernel::{
    FailureReason, KernelExit, KernelLevel, KernelSessionInfo, KernelState, LaunchSpec,
};
use console_domain::output::OutputSource;
use console_domain::run::RunStatus;
use console_integration_tests::harness::{DaemonHarness, STEP, wait_until};
use console_integration_tests::notebook::{
    Answer, HostsGuard, RAW_ONLY_HOST, Request, Seeded, call, host_log, host_refused,
    kernel_sessions, seed, start_kernel, stored_document, stored_lines, wait_kernel,
};
use console_integration_tests::runner::{self, Scenario};
use console_protocol::client::pb;
use console_protocol::common::{WireId, pb as common_pb};

fn main() {
    let scenarios: &[Scenario] = &[
        ("a_full_kernel_queues_numbers_and_records_its_runs", queue_and_outcomes),
        ("a_full_kernel_is_interrupted_reconnected_restarted_and_ends", lifecycle),
        ("background_output_of_a_full_kernel_gets_a_cell_of_its_own", background_output),
    ];
    runner::main(scenarios)
}

/// How long a Full kernel may take to say `Hello` (a cold PowerShell on a busy builder).
const HELLO: Duration = Duration::from_secs(60);

/// The commands of one shell family.
struct Shell {
    powershell: bool,
}

impl Shell {
    fn of(launch: &LaunchSpec) -> Shell {
        let program = launch.program.to_ascii_lowercase();
        Shell { powershell: program.contains("pwsh") || program.contains("powershell") }
    }
    fn print(&self, text: &str) -> String {
        if self.powershell { format!("Write-Output '{text}'") } else { format!("echo '{text}'") }
    }
    fn fail(&self, code: i32) -> String {
        if self.powershell { format!("cmd /c exit {code}") } else { format!("(exit {code})") }
    }
    fn sleep(&self, seconds: u32) -> String {
        if self.powershell {
            format!("Start-Sleep -Seconds {seconds}")
        } else {
            format!("sleep {seconds}")
        }
    }
    fn exit(&self, code: i32) -> String {
        format!("exit {code}")
    }
}

/// The default profile's launch at the level the first run gives it; `None` when it is not
/// Full here.
fn full_launch() -> Option<LaunchSpec> {
    let detection = console_platform::profiles::detect();
    let default = detection.default_id.as_deref()?;
    let detected = detection.profiles.iter().find(|p| p.id == default)?;
    let profile = consoled::notebook::first_run::profile_of(detected)?;
    (profile.launch.level == KernelLevel::Full).then_some(profile.launch)
}

/// Runs `body` against a daemon whose store holds a surface of the default Full profile, or
/// prints `SKIP` when there is none. Afterwards no session host may be left registered.
fn with_full(
    tag: &str,
    body: impl FnOnce(&mut DaemonHarness, &Seeded, &Shell) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let Some(launch) = full_launch() else {
        println!("SKIP: {tag}: the default profile is not Full-level on this machine");
        return Ok(());
    };
    let shell = Shell::of(&launch);
    let mut harness = DaemonHarness::without_daemon(tag)?;
    let seeded = seed(&harness, launch)?;
    let hosts = HostsGuard::new(&harness);
    let result = body(&mut harness, &seeded, &shell);
    let log = harness.log_tail();
    if harness.daemon_running() {
        let _ = harness.kill_daemon();
    }
    let left = hosts.end_all();
    result.map_err(|error| anyhow!("{error:#}\n{log}"))?;
    ensure!(left == 0, "{left} session host(s) were left running\n{log}");
    Ok(())
}

/// Starts the surface's kernel and waits for its `Hello`. `Ok(None)`: the scenario cannot go
/// on here (a host that serves Raw only, or one that cannot be started detached).
fn started(
    harness: &DaemonHarness,
    client: &console_client::Client,
    seeded: &Seeded,
    scenario: &str,
) -> anyhow::Result<Option<KernelSessionInfo>> {
    let info = start_kernel(client, seeded.surface)?;
    let ready = wait_state(client, info.id, HELLO, |s| s == KernelState::Idle || s.is_final())?;
    if ready.state == KernelState::Failed(FailureReason::Other)
        && wait_until(Duration::from_secs(5), || host_log(harness, info.id).contains(RAW_ONLY_HOST))
    {
        println!("SKIP: {scenario}: this session host serves Raw-level kernels only (M1-02)");
        return Ok(None);
    }
    if host_refused(harness, &ready, scenario)? {
        return Ok(None);
    }
    ensure!(ready.state == KernelState::Idle, "the kernel is {:?}", ready.state);
    ensure!(ready.level == KernelLevel::Full, "the kernel fell back to {:?}", ready.level);
    Ok(Some(ready))
}

/// Waits up to `timeout` for the kernel session to be in a state `done` accepts.
fn wait_state(
    client: &console_client::Client,
    id: KernelSessionId,
    timeout: Duration,
    done: impl Fn(KernelState) -> bool,
) -> anyhow::Result<KernelSessionInfo> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(info) = kernel_sessions(client)?.into_iter().find(|info| info.id == id)
            && (done(info.state) || Instant::now() >= deadline)
        {
            return Ok(info);
        }
        ensure!(Instant::now() < deadline, "kernel session {id} is not listed");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn submit(
    client: &console_client::Client,
    document: DocumentId,
    text: String,
) -> anyhow::Result<RunId> {
    let request = Request::SubmitCommand(pb::SubmitCommand { document: document.to_wire(), text });
    let Answer::Run(run) = call(client, request)? else { bail!("expected a run") };
    Ok(RunId::from_bytes(&run.id)?)
}

/// Ends the kernel and waits until it has ended.
fn end(client: &console_client::Client, id: KernelSessionId) -> anyhow::Result<()> {
    let request = Request::EndKernel(pb::EndKernel { kernel_session: id.to_wire() });
    call(client, request)?;
    wait_kernel(client, id, "final", KernelState::is_final)?;
    Ok(())
}

fn text_of(harness: &DaemonHarness, run: RunId) -> anyhow::Result<String> {
    Ok(stored_lines(harness, OutputSource::Run(run))?.join("\n"))
}

fn run_of(doc: &Document, run: RunId) -> anyhow::Result<&console_domain::run::Run> {
    doc.run(run).with_context(|| format!("run {run} is stored"))
}

/// Spec §3.6: runs queue in submission order, are numbered from 1, and end with their own
/// status and output.
fn queue_and_outcomes() -> anyhow::Result<()> {
    let scenario = "a_full_kernel_queues_numbers_and_records_its_runs";
    with_full("fullq", |harness, seeded, shell| {
        let client = harness.restart()?;
        let Some(info) = started(harness, &client, seeded, scenario)? else {
            drop(client);
            return harness.stop();
        };
        let runs = [
            submit(&client, seeded.document, shell.print("one"))?,
            submit(&client, seeded.document, shell.fail(3))?,
            submit(&client, seeded.document, shell.print("two"))?,
        ];
        let idle = wait_state(&client, info.id, STEP, |s| s == KernelState::Idle)?;
        ensure!(idle.state == KernelState::Idle, "{:?}", idle.state);
        end(&client, info.id)?;
        drop(client);
        harness.stop()?;

        let doc = stored_document(harness, seeded.document)?;
        let numbers: Vec<Option<u64>> = runs
            .iter()
            .map(|run| run_of(&doc, *run).map(|r| r.execution_number))
            .collect::<Result<_, _>>()?;
        ensure!(numbers == [Some(1), Some(2), Some(3)], "{numbers:?}");
        let statuses: Vec<RunStatus> = runs
            .iter()
            .map(|run| run_of(&doc, *run).map(|r| r.status))
            .collect::<Result<_, _>>()?;
        ensure!(
            statuses == [RunStatus::Succeeded, RunStatus::Failed(3), RunStatus::Succeeded],
            "{statuses:?}"
        );
        ensure!(text_of(harness, runs[0])?.contains("one"));
        ensure!(text_of(harness, runs[2])?.contains("two"));
        Ok(())
    })
}

/// Spec §3.10, §6.6, §10.4: an interrupt ends the running run and the kernel goes on; a
/// daemon restart reconnects to the kernel, which goes on numbering its runs; a restart starts
/// a new session numbered from 1 with "Kernel restarted"; `exit` ends the kernel with its code.
fn lifecycle() -> anyhow::Result<()> {
    let scenario = "a_full_kernel_is_interrupted_reconnected_restarted_and_ends";
    with_full("fulll", |harness, seeded, shell| {
        let client = harness.restart()?;
        let Some(info) = started(harness, &client, seeded, scenario)? else {
            drop(client);
            return harness.stop();
        };
        let long = submit(&client, seeded.document, shell.sleep(60))?;
        let interrupt = Request::InterruptRun(pb::InterruptRun {
            document: seeded.document.to_wire(),
            run: long.to_wire(),
        });
        let back = wait_until(STEP, || {
            let _ = client.request(interrupt.clone());
            std::thread::sleep(Duration::from_millis(300));
            kernel_sessions(&client).is_ok_and(|all| {
                all.iter().any(|k| k.id == info.id && k.state == KernelState::Idle)
            })
        });
        ensure!(back, "the interrupt ended the run and the kernel went on");

        drop(client);
        harness.kill_daemon()?;
        let client = harness.restart()?;
        let again = wait_state(&client, info.id, STEP, |s| s == KernelState::Idle)?;
        ensure!(again.state == KernelState::Idle, "after the daemon's restart: {:?}", again.state);
        let after = submit(&client, seeded.document, shell.print("after"))?;
        wait_state(&client, info.id, STEP, |s| s == KernelState::Idle)?;

        let restart = Request::RestartKernel(pb::RestartKernel {
            surface: seeded.surface.to_wire(),
            size: Some(common_pb::TerminalSize { cols: 100, rows: 30 }),
        });
        let Answer::KernelSession(second) = call(&client, restart)? else {
            bail!("expected a kernel session")
        };
        let second = KernelSessionInfo::try_from(second)?;
        wait_state(&client, second.id, HELLO, |s| s == KernelState::Idle)?;
        let first_of_second = submit(&client, seeded.document, shell.print("new"))?;
        wait_state(&client, second.id, STEP, |s| s == KernelState::Idle)?;
        let exit = submit(&client, seeded.document, shell.exit(4))?;
        let ended = wait_kernel(&client, second.id, "final", KernelState::is_final)?;
        ensure!(ended.state == KernelState::Ended(KernelExit::Code(4)), "{:?}", ended.state);
        drop(client);
        harness.stop()?;

        let doc = stored_document(harness, seeded.document)?;
        let stopped = run_of(&doc, long)?;
        ensure!(
            stopped.status != RunStatus::Succeeded && stopped.ended_at.is_some(),
            "{stopped:?}"
        );
        ensure!(run_of(&doc, after)?.execution_number == Some(2), "numbering goes on");
        ensure!(run_of(&doc, after)?.status == RunStatus::Succeeded);
        ensure!(text_of(harness, after)?.contains("after"));
        ensure!(run_of(&doc, first_of_second)?.execution_number == Some(1), "a new session");
        ensure!(run_of(&doc, exit)?.ended_at.is_some());
        ensure!(doc.cells().iter().any(|c| matches!(
            c.kind,
            CellKind::System(SystemNotice::KernelRestarted { kernel_session }) if kernel_session == second.id
        )));
        Ok(())
    })
}

/// Spec §4.5 rule 2: output while no run executes goes to an `Output` cell of its own.
fn background_output() -> anyhow::Result<()> {
    let scenario = "background_output_of_a_full_kernel_gets_a_cell_of_its_own";
    with_full("fullbg", |harness, seeded, shell| {
        if shell.powershell {
            // PowerShell has no background job that writes to the terminal on its own.
            println!("SKIP: {scenario}: PowerShell prints no background output");
            return Ok(());
        }
        let client = harness.restart()?;
        let Some(info) = started(harness, &client, seeded, scenario)? else {
            drop(client);
            return harness.stop();
        };
        submit(&client, seeded.document, "(sleep 1; echo background) &".into())?;
        wait_state(&client, info.id, STEP, |s| s == KernelState::Idle)?;
        std::thread::sleep(Duration::from_secs(3));
        end(&client, info.id)?;
        drop(client);
        harness.stop()?;

        let doc = stored_document(harness, seeded.document)?;
        let cells: Vec<_> = doc
            .cells()
            .iter()
            .filter(|c| matches!(c.kind, CellKind::Output(_)))
            .map(|c| c.id)
            .collect();
        let mut texts = Vec::new();
        for cell in cells {
            texts.push(stored_lines(harness, OutputSource::Cell(cell))?.join("\n"));
        }
        ensure!(texts.iter().any(|t| t.contains("background")), "output cells: {texts:?}");
        Ok(())
    })
}
