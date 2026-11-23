//! The command line end to end, without a window (spec §3.6, §3.7, §6.1, F-026, F-044, §18
//! Scenario I): the real `console` binary against a real daemon, session host, and kernel (the
//! machine's default Full-level shell: PowerShell 7 on Windows, bash elsewhere), from a plain
//! terminal (this test's process) and from inside that kernel.
//!
//! * **Scenario I, headless:** `console runbook open` of a file with headings, notes, and three
//!   code blocks makes a notebook of Markdown cells and three imported command cells with no
//!   runs; nothing ran and no kernel started. *Run all* lists the three commands in order; run
//!   as one batch (`run_cells`), the first succeeds, the second fails, and the third never runs.
//! * **Export and import again:** `console runbook export` writes the notebook; parsed again it
//!   is the same cells. With `--output` it carries the outputs as collapsed blocks.
//! * **The commands:** `daemon status`, `ls`, `runbook export`, and `runbook open` inside the
//!   kernel (which starts no window there); `daemon stop` refused while a kernel runs, then
//!   stopping the daemon; every command's exit status without a daemon (3).
//!
//! The scenario with a daemon needs `consoled` and `console-host` built next to `console` in the
//! same command, and on Windows hosts that start detached (`--direct-nextest`):
//!
//! ```text
//! xtask remote run --os windows --gpui --direct-nextest -- nextest run -p console -p consoled \
//!     -p console-host -E 'binary(cli)'
//! ```
//!
//! Without them it prints `SKIP` with the reason, as `tests/show.rs` does.

use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use console_client::runbook::{self, OUTPUT_OPEN};
use console_domain::document::{CellKind, NewCell};
use console_domain::ids::{CellId, KernelSessionId, RunId};
use console_domain::kernel::{KernelLevel, KernelSessionInfo, KernelState, LaunchSpec};
use console_domain::output::OutputSource;
use console_domain::run::{RunOrigin, RunStatus};
use console_integration_tests::follower::Follower;
use console_integration_tests::harness::{DaemonHarness, STEP, unique_channel};
use console_integration_tests::notebook::{
    Answer, HostsGuard, REQUIRE_DETACHMENT, Request, call, host_refused, kernel_sessions, seed,
    start_kernel,
};
use console_integration_tests::runner::{self, Scenario};
use console_protocol::client::pb;
use console_protocol::common::WireId;
use console_protocol::common::handshake::ClientKind;

fn main() {
    let scenarios: &[Scenario] = &[
        ("scenario_i_a_runbook_opens_without_running_and_stops_at_the_failure", scenario_i),
        ("without_a_daemon_every_command_says_so_with_status_3", without_a_daemon),
        ("the_help_names_every_command", help),
    ];
    runner::main(scenarios)
}

/// How long the default kernel may take to say `Hello` (a cold PowerShell on a busy builder).
const HELLO: Duration = Duration::from_secs(60);

/// How long a command of the scenario may run.
const RUN: Duration = Duration::from_secs(60);

fn console() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_console"))
}

/// Whether the daemon and the session host were built next to `console`; `SKIP` otherwise
/// (an error where the real check is required).
fn daemon_built(scenario: &str) -> anyhow::Result<bool> {
    let suffix = std::env::consts::EXE_SUFFIX;
    let missing: Vec<String> = [console_client::DAEMON_PROGRAM_NAME, "console-host"]
        .into_iter()
        .map(|name| console().with_file_name(format!("{name}{suffix}")))
        .filter(|path| !path.is_file())
        .map(|path| path.display().to_string())
        .collect();
    if missing.is_empty() {
        return Ok(true);
    }
    let how = "build them in the same command: `-p console -p consoled -p console-host`";
    ensure!(
        std::env::var_os(REQUIRE_DETACHMENT).is_none(),
        "{scenario}: {} missing, and {REQUIRE_DETACHMENT} is set; {how}",
        missing.join(" and ")
    );
    println!("SKIP: {scenario}: {} missing; {how}", missing.join(" and "));
    Ok(false)
}

/// The machine's default Full-level shell: PowerShell 7 on Windows, bash elsewhere.
fn full_launch() -> Option<LaunchSpec> {
    let wanted = if cfg!(windows) { "host:pwsh" } else { "host:bash" };
    let detection = console_platform::profiles::detect();
    let detected = detection.profiles.iter().find(|p| p.id == wanted)?;
    let profile = consoled::notebook::first_run::profile_of(detected)?;
    (profile.launch.level == KernelLevel::Full).then_some(profile.launch)
}

/// Runs `console` on `channel` with `args`, outside Console (no CROP variables).
fn cli(channel: &str, args: &[&str]) -> anyhow::Result<Output> {
    Command::new(console())
        .arg("--channel")
        .arg(channel)
        .args(args)
        .env_remove(console_crop::ENDPOINT_VARIABLE)
        .env_remove(console_crop::TOKEN_VARIABLE)
        .env_remove(console_platform::procenv::KERNEL_SESSION_VARIABLE)
        .output()
        .with_context(|| format!("console {}", args.join(" ")))
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n")
}

/// `output` succeeded and its standard output holds `expected`.
fn says(output: &Output, expected: &str) -> anyhow::Result<()> {
    ensure!(
        output.status.success() && stdout(output).contains(expected),
        "expected success and {expected:?}: {:?}\nstdout: {}\nstderr: {}",
        output.status,
        stdout(output),
        stderr(output)
    );
    Ok(())
}

/// `output` ended with exit status `code` and its standard error holds `expected`.
fn refuses(output: &Output, code: i32, expected: &str) -> anyhow::Result<()> {
    ensure!(
        output.status.code() == Some(code) && stderr(output).contains(expected),
        "expected exit status {code} and {expected:?}: {:?}\nstdout: {}\nstderr: {}",
        output.status,
        stdout(output),
        stderr(output)
    );
    Ok(())
}

/// A single-quoted shell word for `text` (PowerShell and POSIX shells alike).
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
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

/// The whole output of `run`, as text.
fn output_text(client: &console_client::Client, run: RunId) -> anyhow::Result<String> {
    let lines = client.fetch_output(OutputSource::Run(run), 0, 10_000)?;
    let text: Vec<&str> =
        lines.lines.iter().filter(|line| !line.is_marker()).map(|line| line.text.text()).collect();
    Ok(text.join("\n"))
}

/// Spec §18 Scenario I (headless), export and import again, and the commands inside the kernel
/// and outside (see the top of this file).
#[allow(clippy::too_many_lines)] // One scenario, told in order.
fn scenario_i() -> anyhow::Result<()> {
    if !daemon_built("scenario I")? {
        return Ok(());
    }
    let Some(launch) = full_launch() else {
        ensure!(std::env::var_os(REQUIRE_DETACHMENT).is_none(), "no Full-level shell here");
        println!("SKIP: scenario I: no Full-level PowerShell 7 or bash on this machine");
        return Ok(());
    };
    let powershell = {
        let program = launch.program.to_ascii_lowercase();
        program.contains("pwsh") || program.contains("powershell")
    };
    let language = runbook::kernel_language(&launch);
    // The second command fails with exit status 3 without ending the shell.
    let commands: [&str; 3] = if powershell {
        ["Write-Output first-step", "cmd /c exit 3", "Write-Output never-runs"]
    } else {
        ["echo first-step", "(exit 3)", "echo never-runs"]
    };
    let text = format!(
        "# Deploy\n\nThree steps; the second fails.\n\n## Check\n\n```{language}\n{}\n```\n\n\
         Then:\n\n```{language}\n{}\n```\n\n```{language}\n{}\n```\n",
        commands[0], commands[1], commands[2]
    );
    let files = tempfile::tempdir()?;
    let file = files.path().join("deploy.md");
    std::fs::write(&file, &text)?;
    let expected = runbook::parse(&text)?.cells_for(&launch)?.cells;

    let mut harness = DaemonHarness::without_daemon("scni")?;
    seed(&harness, launch.clone())?;
    let channel = harness.channel().as_str().to_owned();
    let hosts = HostsGuard::new(&harness);
    let result = (|| -> anyhow::Result<()> {
        let client = harness.restart()?;
        let path = file.display().to_string();

        // Open: a notebook and a view of its own; nothing ran, no kernel started.
        let opened =
            cli(&channel, &["runbook", "open", &path, "--profile", "Test kernel", "--no-window"])?;
        says(&opened, "(3 command(s), none run)")?;
        let surface = client
            .list_surfaces()?
            .into_iter()
            .find(|surface| surface.title == "Deploy")
            .context("the runbook's notebook")?;
        ensure!(surface.kernel.is_none(), "no kernel starts on open: {surface:?}");
        let mut views = Vec::new();
        for workspace in client.list_workspaces()? {
            views.extend(client.list_views(workspace.id)?);
        }
        ensure!(
            views.iter().any(|view| view.name == "Deploy"
                && view.panes().iter().any(|pane| pane.surface == surface.id)),
            "a view of its own shows it: {views:?}"
        );
        // A workspace that is not there: refused before anything is imported.
        let notebooks = client.list_surfaces()?.len();
        let typo = ["runbook", "open", path.as_str(), "--workspace", "No such", "--no-window"];
        refuses(&cli(&channel, &typo)?, 1, "no workspace is called")?;
        ensure!(client.list_surfaces()?.len() == notebooks, "no notebook is left behind");
        let mut follower = Follower::new(harness.client(ClientKind::Gui)?);
        follower.subscribe(surface.document)?;
        follower.until("the document", STEP, |f| f.document().is_ok())?;
        let document = follower.document()?.clone();
        let imported: Vec<NewCell> = document
            .cells()
            .iter()
            .filter_map(|cell| match &cell.kind {
                CellKind::Markdown { source } => Some(NewCell::Markdown(source.clone())),
                CellKind::Command(command) => Some(NewCell::Command(command.text.clone())),
                _ => None,
            })
            .collect();
        ensure!(imported == expected, "the cells as parsed: {imported:?}");
        ensure!(document.runs().next().is_none(), "nothing ran");
        // Run all lists the three commands, in order, each imported.
        let batch: Vec<(CellId, u64, String)> = document
            .cells()
            .iter()
            .filter_map(|cell| match &cell.kind {
                CellKind::Command(command) => Some((cell.id, cell.revision, command.text.clone())),
                _ => None,
            })
            .collect();
        let listed: Vec<&str> = batch.iter().map(|(_, _, text)| text.as_str()).collect();
        ensure!(listed == commands, "Run all lists {listed:?}");
        ensure!(
            batch.iter().all(|(cell, _, _)| document.cell(*cell).is_some_and(|c| c.imported()))
        );

        // Run all, confirmed: the kernel starts, the batch runs and stops at the failure.
        let info = start_kernel(&client, surface.id)?;
        let ready =
            wait_state(&client, info.id, HELLO, |s| s == KernelState::Idle || s.is_final())?;
        if host_refused(&harness, &ready, "scenario_i")? {
            drop((client, follower));
            return harness.stop();
        }
        ensure!(ready.state == KernelState::Idle, "the kernel is {:?}", ready.state);
        let cells: Vec<(CellId, u64)> = batch.iter().map(|(cell, rev, _)| (*cell, *rev)).collect();
        let runs = client.run_cells(surface.document, &cells, false)?;
        ensure!(runs.len() == 3, "{runs:?}");
        let first = follower.finished(runs[0], RUN)?;
        ensure!(first.status == RunStatus::Succeeded, "the first command: {:?}", first.status);
        ensure!(first.origin == RunOrigin::Runbook, "a runbook's first run is marked");
        let second = follower.finished(runs[1], RUN)?;
        ensure!(second.status == RunStatus::Failed(3), "the second command: {:?}", second.status);
        follower.until("the third command withdrawn", STEP, |f| {
            f.document().is_ok_and(|document| document.run(runs[2]).is_none())
        })?;
        let after = follower.document()?.clone();
        let third = after.cell(batch[2].0).context("the third cell")?;
        ensure!(
            matches!(&third.kind, CellKind::Command(command) if command.runs.is_empty()),
            "the third command never ran: {third:?}"
        );
        ensure!(output_text(&client, runs[0])?.contains("first-step"), "the first output");

        // Export, and import again: the same cells. With the outputs, as collapsed blocks.
        let exported = files.path().join("exported.md");
        let exported_path = exported.display().to_string();
        says(&cli(&channel, &["runbook", "export", "Deploy", &exported_path])?, "Exported")?;
        let again = runbook::parse(&std::fs::read_to_string(&exported)?)?.cells_for(&launch)?;
        ensure!(again.cells == expected, "export and import keep the cells: {:?}", again.cells);
        refuses(&cli(&channel, &["runbook", "export", "Deploy", &exported_path])?, 1, "--force")?;
        let with_output = files.path().join("with-output.md");
        let with_output_path = with_output.display().to_string();
        let out = cli(
            &channel,
            &["runbook", "export", &surface.id.to_string(), &with_output_path, "--output"],
        )?;
        says(&out, "Exported")?;
        let written = std::fs::read_to_string(&with_output)?;
        ensure!(written.contains(OUTPUT_OPEN) && written.contains("first-step"), "{written}");
        let again = runbook::parse(&written)?.cells_for(&launch)?;
        ensure!(again.cells == expected, "outputs are left out on import: {:?}", again.cells);

        // The commands from a plain terminal.
        let status = cli(&channel, &["daemon", "status"])?;
        says(&status, "Daemon: running")?;
        says(&status, "Kernel sessions: 1")?;
        says(&cli(&channel, &["ls"])?, "Deploy")?;

        // And from inside the kernel, without `--channel`: the kernel's `CONSOLE_CHANNEL` names
        // its daemon's channel (spec §6.8).
        let program = quoted(&console().display().to_string());
        let call_cli = |args: &str| {
            if powershell { format!("& {program} {args}") } else { format!("{program} {args}") }
        };
        let inside = files.path().join("inside.md");
        let inside_path = quoted(&inside.display().to_string());
        for (args, expect) in [
            ("daemon status".to_owned(), "Daemon: running".to_owned()),
            ("ls".to_owned(), "Deploy".to_owned()),
            (format!("runbook export Deploy {inside_path}"), "Exported".to_owned()),
            (
                format!("runbook open {} --profile {}", quoted(&path), quoted("Test kernel")),
                "No window is open".to_owned(),
            ),
        ] {
            let text = call_cli(&args);
            let request = Request::SubmitCommand(pb::SubmitCommand {
                document: surface.document.to_wire(),
                text,
            });
            let Answer::Run(run) = call(&client, request)? else { bail!("expected a run") };
            let run = RunId::from_bytes(&run.id)?;
            let finished = follower.finished(run, RUN)?;
            let output = output_text(&client, run)?;
            ensure!(
                finished.status == RunStatus::Succeeded && output.contains(&expect),
                "`console {args}` in the kernel: {:?}, expected {expect:?} in:\n{output}",
                finished.status
            );
        }
        ensure!(inside.is_file(), "the export inside the kernel wrote its file");

        // Stop: refused while the kernel runs, done once it ended; never a kill.
        refuses(&cli(&channel, &["daemon", "stop"])?, 1, "running kernel session")?;
        let end = Request::EndKernel(pb::EndKernel { kernel_session: info.id.to_wire() });
        call(&client, end)?;
        wait_state(&client, info.id, STEP, KernelState::is_final)?;
        drop((client, follower));
        says(&cli(&channel, &["daemon", "stop"])?, "Daemon stopped")?;
        let code = harness.wait_exit(STEP)?;
        ensure!(code == 0, "the daemon exited with {code}");
        let status = cli(&channel, &["daemon", "status"])?;
        ensure!(status.status.code() == Some(3), "{status:?}");
        ensure!(stdout(&status).contains("Daemon: not running"), "{}", stdout(&status));
        Ok(())
    })();
    let log = harness.log_tail();
    if harness.daemon_running() {
        let _ = harness.kill_daemon();
    }
    let left = hosts.end_all();
    result.map_err(|error| anyhow!("{error:#}\n{log}"))?;
    ensure!(left == 0, "{left} session host(s) were left running\n{log}");
    Ok(())
}

/// Spec F-044: without a daemon, `daemon status`, `daemon stop`, `ls`, and `runbook export`
/// start none and end with exit status 3; `runbook open` of a file that cannot be read ends
/// with 2 before it reaches any daemon.
fn without_a_daemon() -> anyhow::Result<()> {
    let channel = unique_channel("cli")?;
    let channel = channel.as_str();
    for args in [
        &["daemon", "status"][..],
        &["daemon", "stop"],
        &["ls"],
        &["runbook", "export", "X", "x.md"],
    ] {
        refuses(&cli(channel, args)?, 3, "no daemon is running")?;
    }
    let status = cli(channel, &["daemon", "status"])?;
    ensure!(stdout(&status).contains("Daemon: not running"), "{}", stdout(&status));
    let missing = cli(channel, &["runbook", "open", "no-such-runbook.md", "--no-window"])?;
    refuses(&missing, 2, "cannot read")?;
    // A window option with a command is a mistake of the command line.
    refuses(&cli(channel, &["--no-daemon", "ls"])?, 2, "is an option of the window")?;
    Ok(())
}

/// The help names every command and what the exit statuses mean.
fn help() -> anyhow::Result<()> {
    let output = Command::new(console()).arg("--help").output()?;
    ensure!(output.status.success(), "{output:?}");
    let text = stdout(&output);
    for word in ["show", "runbook", "daemon", "ls", "3 no daemon runs"] {
        ensure!(text.contains(word), "{word:?} is not in the help:\n{text}");
    }
    let runbook = Command::new(console()).args(["runbook", "--help"]).output()?;
    ensure!(stdout(&runbook).contains("open") && stdout(&runbook).contains("export"));
    Ok(())
}
