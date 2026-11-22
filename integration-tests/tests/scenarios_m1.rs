//! Spec §18 Scenarios A, C, D, E, F, G end to end without a window: a fresh store, the first
//! client, the default profile's kernel at Full level in a real session host, and real programs
//! (`git`, `nvim`, `python`, `ping`), driven through `console-client` the way the GUI drives the
//! daemon (submitted commands, watched screens, key events, interrupts).
//!
//! Every scenario starts a daemon on a channel of its own as a child of the test, lets the first
//! GUI client create the default workspace (Scenario A's "fresh install"), and ends its kernel
//! and daemon through the daemon. A tool the machine lacks prints `SKIP` on a developer's
//! machine and fails where session hosts must start detached (`CONSOLE_REQUIRE_DETACHMENT`, set
//! on builders by `remote run --direct-nextest`). The commands are the default kernel's
//! ([`COMMANDS`]): PowerShell's on Windows, bash's elsewhere (the login shell of the farm's
//! Linux builders; another login shell prints `SKIP`). Scenario G runs in Git Bash at Prompt
//! level on Windows and in the default bash at Full level elsewhere.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use console_client::Client;
use console_domain::document::CellKind;
use console_domain::ids::{DocumentId, KernelSessionId, RunId, SurfaceId};
use console_domain::kernel::{KernelLevel, KernelSessionInfo, KernelState, TerminalSize};
use console_domain::run::RunStatus;
use console_domain::workspace::Surface;
use console_integration_tests::follower::{Follower, ctrl, type_text};
use console_integration_tests::harness::{DaemonHarness, STEP, wait_until};
use console_integration_tests::notebook::{
    Answer, HostsGuard, REQUIRE_DETACHMENT, Request, call, host_log, host_refused, kernel_sessions,
    seed, start_kernel,
};
use console_integration_tests::runner::{self, Scenario};
use console_protocol::client::pb;
use console_protocol::common::WireId;
use console_protocol::common::handshake::ClientKind;

fn main() {
    let scenarios: &[Scenario] = &[
        ("scenario_a_first_notebook_runs_git_status", a_first_notebook),
        ("scenario_c_a_run_goes_on_while_the_client_is_away", c_close_and_return),
        ("scenario_d_a_full_screen_program_leaves_one_cell", d_full_screen),
        ("scenario_e_a_repl_answers_and_the_queued_command_runs_after", e_repl),
        ("scenario_f_interrupt_ends_the_program_and_keeps_the_kernel_state", f_interrupt),
        ("scenario_f_ctrl_c_in_the_live_cell_shows_interrupted", f_ctrl_c_key),
        ("scenario_g_background_output_lands_in_its_own_cell", g_background_output),
        ("scenario_g_fifty_git_bash_runs_back_to_back", g_fifty_runs_back_to_back),
    ];
    runner::main(scenarios)
}

/// How long the default kernel may take to say `Hello` (a cold PowerShell on a busy builder).
const HELLO: Duration = Duration::from_secs(60);
/// How long a run of a quick command may take.
const RUN: Duration = Duration::from_secs(30);

/// What a scenario knows of the default notebook the first run made.
struct Notebook {
    surface: SurfaceId,
    document: DocumentId,
    kernel: KernelSessionId,
    shell: String,
}

/// A temporary directory that is a git repository with one untracked file.
struct Repo {
    dir: tempfile::TempDir,
}

impl Repo {
    fn new() -> anyhow::Result<Option<Repo>> {
        if !on_path("git") {
            return tool_missing("git").map(|()| None);
        }
        let dir = tempfile::Builder::new().prefix("scen-").tempdir()?;
        let git = Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .context("git init")?;
        ensure!(git.success(), "git init failed");
        std::fs::write(dir.path().join("notes.txt"), "hello\n")?;
        Ok(Some(Repo { dir }))
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    /// What `git status` prints in the repository, as the lines a terminal shows.
    fn expected_status(&self) -> anyhow::Result<Vec<String>> {
        let out = Command::new("git").args(["status"]).current_dir(self.path()).output()?;
        ensure!(out.status.success(), "git status failed");
        // A terminal expands the tab before a file name to the next multiple of 8 columns.
        Ok(trimmed(&String::from_utf8_lossy(&out.stdout).replace('\t', "        ")))
    }
}

/// `text` as lines without trailing blanks: how a cell's output compares with a program's.
fn trimmed(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text.lines().map(|l| l.trim_end().to_owned()).collect();
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

fn on_path(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else { return false };
    let suffixes: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat", ""] } else { &[""] };
    std::env::split_paths(&path)
        .any(|dir| suffixes.iter().any(|s| dir.join(format!("{program}{s}")).is_file()))
}

/// A missing tool: `SKIP` on a developer's machine, an error on a builder.
fn tool_missing(tool: &str) -> anyhow::Result<()> {
    ensure!(std::env::var_os(REQUIRE_DETACHMENT).is_none(), "{tool} is not on this builder's PATH");
    println!("SKIP: {tool} is not installed here");
    Ok(())
}

/// The scenarios' commands in the default kernel's language: PowerShell on Windows (the default
/// profile there), the login shell's (bash on the farm's Linux builders) elsewhere.
struct Commands {
    /// Prints `ready`.
    ready: &'static str,
    /// Prints `tick 1` … `tick 400`, one every 250 ms.
    ticks: &'static str,
    /// The Python REPL.
    python: &'static str,
    /// Prints `after-python`.
    after_python: &'static str,
    /// Sets the variable `marker` to 4242.
    set_marker: &'static str,
    /// Pings localhost until interrupted.
    ping: &'static str,
    /// What a ping reply line contains.
    reply: &'static str,
    /// Prints `marker=<marker> cwd=<working directory>`.
    show_marker: &'static str,
}

const COMMANDS: Commands = if cfg!(windows) {
    Commands {
        ready: "Write-Output 'ready'",
        ticks: "1..400 | ForEach-Object { \"tick $_\"; Start-Sleep -Milliseconds 250 }",
        python: "python",
        after_python: "Write-Output 'after-python'",
        set_marker: "$marker = 4242",
        ping: "ping -t localhost",
        reply: "Reply from",
        show_marker: "\"marker=$marker cwd=$PWD\"",
    }
} else {
    Commands {
        ready: "echo ready",
        ticks: "for i in $(seq 1 400); do echo \"tick $i\"; sleep 0.25; done",
        python: "python3",
        after_python: "echo after-python",
        set_marker: "marker=4242",
        ping: "ping localhost",
        reply: "bytes from",
        show_marker: "echo \"marker=$marker cwd=$PWD\"",
    }
};

/// Shell text that makes `dir` the working directory.
fn enter(dir: &Path) -> String {
    if cfg!(windows) {
        format!("Set-Location -LiteralPath '{}'", dir.display())
    } else {
        format!("cd -- '{}'", dir.display())
    }
}

/// Runs `body` against a fresh daemon whose first GUI client made the default notebook, with a
/// follower subscribed to its document. Afterwards the kernel and the daemon are ended and no
/// session host may be left.
fn with_default_notebook(
    tag: &str,
    body: impl FnOnce(&mut DaemonHarness, &mut Follower, &Notebook) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut harness = DaemonHarness::without_daemon(tag)?;
    let hosts = HostsGuard::new(&harness);
    let result = (|| -> anyhow::Result<()> {
        let cli = harness.restart()?;
        let gui = harness.client(ClientKind::Gui)?;
        let Some(notebook) = first_notebook(&harness, &gui, tag)? else {
            drop((cli, gui));
            return harness.stop();
        };
        let mut follower = Follower::new(gui);
        follower.subscribe(notebook.document)?;
        // The commands are PowerShell's on Windows and a POSIX shell's elsewhere ([`COMMANDS`]).
        let shell = Path::new(&notebook.shell).file_name().and_then(|name| name.to_str());
        let outcome = if cfg!(windows) || matches!(shell, Some("bash" | "zsh")) {
            body(&mut harness, &mut follower, &notebook)
        } else {
            println!("SKIP: {tag}: the default kernel {} is not bash or zsh", notebook.shell);
            Ok(())
        };
        if outcome.is_ok() {
            let end =
                Request::EndKernel(pb::EndKernel { kernel_session: notebook.kernel.to_wire() });
            let _ = follower.client().request(end);
            let _ = wait_until(STEP, || {
                kernel_sessions(follower.client()).is_ok_and(|all| {
                    all.iter().any(|k| k.id == notebook.kernel && k.state.is_final())
                })
            });
        }
        drop((cli, follower));
        let _ = harness.stop();
        outcome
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

/// Scenario A's first half: the first GUI client finds one surface of the default profile with
/// its kernel running at Full level and waiting. `None`: a host that cannot start detached.
fn first_notebook(
    harness: &DaemonHarness,
    gui: &Client,
    scenario: &str,
) -> anyhow::Result<Option<Notebook>> {
    let list = || Request::ListSurfaces(pb::ListSurfaces { after: Vec::new(), limit: 0 });
    let mut surface = None;
    ensure!(
        wait_until(STEP, || {
            if let Ok(Answer::Surfaces(page)) = call(gui, list()) {
                surface = page.surfaces.into_iter().next();
            }
            surface.is_some()
        }),
        "the first run made no surface"
    );
    let surface = Surface::try_from(surface.context("a surface")?)?;
    let kernel = surface.kernel.context("the surface's kernel was started")?;
    let mut info: Option<KernelSessionInfo> = None;
    wait_until(HELLO, || {
        info = kernel_sessions(gui).ok().and_then(|all| all.into_iter().find(|k| k.id == kernel));
        info.as_ref().is_some_and(|k| k.state != KernelState::Starting)
    });
    let info = info.context("the kernel is listed")?;
    if host_refused(harness, &info, scenario)? {
        return Ok(None);
    }
    ensure!(info.state == KernelState::Idle, "the kernel is {:?}", info.state);
    ensure!(info.level == KernelLevel::Full, "the default kernel is {:?}, not Full", info.level);
    Ok(Some(Notebook {
        surface: surface.id,
        document: surface.document,
        kernel,
        shell: info.launch.program.clone(),
    }))
}

/// Submits `text` and returns the queued run's id.
fn submit(follower: &Follower, document: DocumentId, text: &str) -> anyhow::Result<RunId> {
    Ok(follower.client().submit_command(document, text)?.id)
}

/// Submits `text` and waits for the run to finish.
fn run_to_end(
    follower: &mut Follower,
    notebook: &Notebook,
    text: &str,
) -> anyhow::Result<console_domain::run::Run> {
    let run = submit(follower, notebook.document, text)?;
    follower.finished(run, RUN)
}

/// Waits until `run` is running in the replica.
fn running(follower: &mut Follower, run: RunId) -> anyhow::Result<()> {
    follower.until("the run to start", RUN, |f| {
        f.status(run).is_some_and(|s| s != RunStatus::Queued)
    })?;
    ensure!(follower.status(run) == Some(RunStatus::Running), "{:?}", follower.status(run));
    Ok(())
}

/// Waits until the kernel is idle again.
fn idle(follower: &Follower, notebook: &Notebook) -> anyhow::Result<()> {
    let back = wait_until(RUN, || {
        kernel_sessions(follower.client()).is_ok_and(|all| {
            all.iter().any(|k| k.id == notebook.kernel && k.state == KernelState::Idle)
        })
    });
    ensure!(back, "the kernel did not become idle");
    Ok(())
}

fn path_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Scenario A (spec §18): on a fresh install the first client finds the default workspace and
/// view with one notebook surface whose kernel runs the default profile at Full level; running
/// `git status` gives a command cell with the exact command, its output, exit status 0, a
/// duration, and the working directory, and the kernel is ready for the next command.
fn a_first_notebook() -> anyhow::Result<()> {
    let Some(repo) = Repo::new()? else { return Ok(()) };
    with_default_notebook("scena", |harness, follower, notebook| {
        // The default workspace and its one view (F-001).
        let gui = harness.client(ClientKind::Gui)?;
        let Answer::Workspaces(workspaces) = call(
            &gui,
            Request::ListWorkspaces(pb::ListWorkspaces { after: Vec::new(), limit: 0 }),
        )?
        else {
            bail!("workspaces")
        };
        ensure!(workspaces.workspaces.len() == 1, "one default workspace");
        let views = Request::ListViews(pb::ListViews {
            workspace: workspaces.workspaces[0].id.clone(),
            after: Vec::new(),
            limit: 0,
        });
        let Answer::Views(views) = call(&gui, views)? else { bail!("views") };
        ensure!(views.views.len() == 1, "one default view");
        let _ = notebook.surface;
        println!("kernel program: {}", notebook.shell);

        run_to_end(follower, notebook, &enter(repo.path()))?;
        let began = Instant::now();
        let run = run_to_end(follower, notebook, "git status")?;
        let wall = began.elapsed();
        ensure!(run.submitted_text == "git status", "the exact command: {:?}", run.submitted_text);
        ensure!(run.status == RunStatus::Succeeded, "exit status 0: {:?}", run.status);
        ensure!(run.verified, "a Full-level run is verified");
        let (start, end) = (run.started_at.context("start")?, run.ended_at.context("end")?);
        ensure!(end >= start, "a duration");
        ensure!(
            Duration::from_millis(end.0 - start.0) <= wall,
            "the duration {}ms is within the wall time {wall:?}",
            end.0 - start.0
        );
        let cwd = format!("{:?}", run.cwd_after.context("the working directory")?);
        ensure!(cwd.contains(&path_name(repo.path())), "cwd {cwd} is the repository");
        let shown = trimmed(&follower.output(run.id)?.join("\n"));
        let expected = repo.expected_status()?;
        ensure!(shown == expected, "output {shown:?}, expected {expected:?}");
        // The cell is one command cell holding the run, and the editor may go on.
        let document = follower.document()?;
        let cell = document.cell(run.cell).context("the run's cell")?;
        ensure!(matches!(cell.kind, CellKind::Command(_)));
        idle(follower, notebook)?;
        let next = run_to_end(follower, notebook, COMMANDS.ready)?;
        ensure!(next.status == RunStatus::Succeeded && next.execution_number == Some(3));
        Ok(())
    })
}

/// The largest `tick N` on a screen's text.
fn last_tick(screen: &str) -> Option<u32> {
    screen
        .lines()
        .filter_map(|line| line.trim().strip_prefix("tick ")?.trim().parse::<u32>().ok())
        .max()
}

/// Scenario C (spec §18, F-012): a long-running command keeps running while the client goes
/// away; the next client finds the same document, the run still live, and the output produced
/// meanwhile.
fn c_close_and_return() -> anyhow::Result<()> {
    with_default_notebook("scenc", |harness, follower, notebook| {
        let run = submit(follower, notebook.document, COMMANDS.ticks)?;
        running(follower, run)?;
        follower.watch(run)?;
        follower.until("some ticks", RUN, |f| last_tick(&f.screen_text(run)) >= Some(4))?;
        let seen = last_tick(&follower.screen_text(run)).context("a tick")?;
        let layout_before = follower.document()?.cells().len();

        // The GUI goes away: its connection closes. The run keeps going for a while.
        let surface = notebook.surface;
        drop(std::mem::replace(follower, Follower::new(harness.client(ClientKind::Gui)?)));
        std::thread::sleep(Duration::from_secs(4));

        // Reopen: the same document, the run still live, the same kernel.
        follower.subscribe(notebook.document)?;
        ensure!(follower.document()?.cells().len() == layout_before, "the same cells");
        ensure!(follower.status(run) == Some(RunStatus::Running), "{:?}", follower.status(run));
        let surfaces = Request::ListSurfaces(pb::ListSurfaces { after: Vec::new(), limit: 0 });
        let Answer::Surfaces(page) = call(follower.client(), surfaces)? else { bail!("surfaces") };
        ensure!(
            page.surfaces.len() == 1 && page.surfaces[0].id == surface.to_wire(),
            "same surface"
        );
        follower.watch(run)?;
        follower.until("the live screen", RUN, |f| last_tick(&f.screen_text(run)).is_some())?;
        let now = last_tick(&follower.screen_text(run)).context("a tick")?;
        ensure!(now >= seen + 8, "ticks produced while away are on the screen: {seen} -> {now}");

        // Stop it; its output holds every tick once, in order, including those from while away.
        follower.client().interrupt_run(notebook.document, run)?;
        let finished = follower.finished(run, RUN)?;
        ensure!(finished.status == RunStatus::Interrupted, "{:?}", finished.status);
        let lines = follower.output(run)?;
        let ticks: Vec<u32> = lines
            .iter()
            .filter_map(|l| l.trim().strip_prefix("tick ")?.trim().parse().ok())
            .collect();
        ensure!(ticks.windows(2).all(|w| w[1] == w[0] + 1), "ticks in order, none lost: {ticks:?}");
        ensure!(ticks.first() == Some(&1) && ticks.last().is_some_and(|t| *t >= now));
        Ok(())
    })
}

/// Scenario D (spec §18, F-007): `nvim notes.txt` enters the alternate screen, `:q` leaves it;
/// the document holds exactly one cell for the run and no intermediate frames.
fn d_full_screen() -> anyhow::Result<()> {
    if !on_path("nvim") {
        return tool_missing("nvim");
    }
    let dir = tempfile::Builder::new().prefix("scen-").tempdir()?;
    with_default_notebook("scend", |_, follower, notebook| {
        run_to_end(follower, notebook, &enter(dir.path()))?;
        let cells_before = follower.document()?.cells().len();
        let run = submit(follower, notebook.document, "nvim notes.txt")?;
        running(follower, run)?;
        follower.watch(run)?;
        follower.until("the alternate screen", RUN, |f| {
            f.screen(run).is_some_and(|s| s.alternate()) && f.screen_text(run).contains("notes.txt")
        })?;
        type_text(follower.client(), run, ":q\n")?;
        let finished = follower.finished(run, RUN)?;
        ensure!(finished.status == RunStatus::Succeeded, "{:?}", finished.status);
        ensure!(finished.interactive, "the run records that it was interactive");
        let document = follower.document()?;
        ensure!(
            document.cells().len() == cells_before + 1,
            "exactly one cell for the run: {} -> {}",
            cells_before,
            document.cells().len()
        );
        let lines = follower.output(run)?;
        ensure!(
            !lines.iter().any(|l| l.trim_start().starts_with('~')),
            "no stored frame of the editor: {lines:?}"
        );
        idle(follower, notebook)?;
        Ok(())
    })
}

/// Scenario E (spec §18): `python` is live and answers typed lines; a command submitted while it
/// runs is queued and runs after it exits.
fn e_repl() -> anyhow::Result<()> {
    if !on_path(COMMANDS.python) {
        return tool_missing(COMMANDS.python);
    }
    with_default_notebook("scene", |_, follower, notebook| {
        let python = submit(follower, notebook.document, COMMANDS.python)?;
        running(follower, python)?;
        follower.watch(python)?;
        follower.until("the prompt", RUN, |f| f.screen_text(python).contains(">>>"))?;
        type_text(follower.client(), python, "print(6*7)\n")?;
        follower.until("the answer", RUN, |f| {
            f.screen_text(python).lines().any(|l| l.trim() == "42")
        })?;
        // Escape returns focus to the editor in the GUI; a command submitted there is queued.
        let queued = submit(follower, notebook.document, COMMANDS.after_python)?;
        follower.until("the queued run", RUN, |f| f.status(queued).is_some())?;
        ensure!(follower.status(queued) == Some(RunStatus::Queued), "queued while python runs");
        ensure!(follower.status(python) == Some(RunStatus::Running));
        type_text(follower.client(), python, "exit()\n")?;
        let first = follower.finished(python, RUN)?;
        ensure!(first.status == RunStatus::Succeeded, "{:?}", first.status);
        let second = follower.finished(queued, RUN)?;
        ensure!(second.status == RunStatus::Succeeded, "{:?}", second.status);
        ensure!(second.started_at >= first.ended_at, "the queued run started after python ended");
        ensure!(second.execution_number > first.execution_number);
        ensure!(follower.output(queued)?.iter().any(|l| l.contains("after-python")));
        ensure!(follower.output(python)?.iter().any(|l| l.trim() == "42"), "the transcript");
        Ok(())
    })
}

/// Scenario F with the interrupt request the GUI sends for an empty editor's Ctrl-C (spec §3.5).
fn f_interrupt() -> anyhow::Result<()> {
    interrupt_ping("scenf", false)
}

/// Scenario F as written (spec §18): Ctrl-C pressed in the live cell is a key event.
fn f_ctrl_c_key() -> anyhow::Result<()> {
    interrupt_ping("scenk", true)
}

/// Scenario F (spec §18): Ctrl-C in a live `ping -t localhost` ends the program, the run shows
/// Interrupted, and the kernel is idle with its working directory and variables intact. `key`:
/// Ctrl-C is a key event of the live cell, else the daemon's interrupt request.
fn interrupt_ping(tag: &str, key: bool) -> anyhow::Result<()> {
    let dir = tempfile::Builder::new().prefix("scen-").tempdir()?;
    with_default_notebook(tag, |_, follower, notebook| {
        run_to_end(follower, notebook, COMMANDS.set_marker)?;
        run_to_end(follower, notebook, &enter(dir.path()))?;
        let ping = submit(follower, notebook.document, COMMANDS.ping)?;
        running(follower, ping)?;
        follower.watch(ping)?;
        follower.until("a reply", RUN, |f| f.screen_text(ping).contains(COMMANDS.reply))?;
        if key {
            follower.client().input(ping, &ctrl('c'))?;
        } else {
            follower.client().interrupt_run(notebook.document, ping)?;
        }
        let ended = follower.finished(ping, RUN)?;
        ensure!(ended.status == RunStatus::Interrupted, "{:?}", ended.status);
        idle(follower, notebook)?;
        let after = run_to_end(follower, notebook, COMMANDS.show_marker)?;
        ensure!(after.status == RunStatus::Succeeded, "{:?}", after.status);
        let text = follower.output(after.id)?.join("\n");
        ensure!(text.contains("marker=4242"), "variables intact: {text}");
        ensure!(text.contains(&path_name(dir.path())), "cwd intact: {text}");
        Ok(())
    })
}

/// The launch of Git Bash at Prompt level (spec §4.2, ADR-102), when this build has it.
fn git_bash_launch() -> Option<console_domain::kernel::LaunchSpec> {
    let detection = console_platform::profiles::detect();
    let detected = detection.profiles.iter().find(|p| p.id == "host:git-bash")?;
    let profile = consoled::notebook::first_run::profile_of(detected)?;
    (profile.launch.level == KernelLevel::Prompt).then_some(profile.launch)
}

/// What a Git Bash scenario knows of its notebook.
struct GitBash {
    document: DocumentId,
    kernel: KernelSessionId,
}

/// Runs `body` against a fresh daemon with a seeded Git Bash notebook whose kernel is idle at
/// Prompt level, with a follower subscribed to its document. With `starting_size` the client
/// gives the kernel that size while it starts, as a window does for a new notebook. Afterwards
/// the kernel and the daemon are ended and no session host may be left. `SKIP` off Windows and
/// without Git Bash.
fn with_git_bash(
    tag: &str,
    starting_size: Option<TerminalSize>,
    body: impl FnOnce(&mut Follower, &GitBash) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    if !cfg!(windows) {
        println!("SKIP: {tag}: Git Bash is a Windows shell");
        return Ok(());
    }
    let Some(launch) = git_bash_launch() else {
        println!("SKIP: {tag}: this build has no Prompt-level Git Bash kernel");
        return Ok(());
    };
    let mut harness = DaemonHarness::without_daemon(tag)?;
    let hosts = HostsGuard::new(&harness);
    let result = (|| -> anyhow::Result<()> {
        let seeded = seed(&harness, launch)?;
        let client = harness.restart()?;
        let info = start_kernel(&client, seeded.surface)?;
        if let Some(size) = starting_size {
            client.resize(info.id, size, true)?;
        }
        let mut ready = None;
        wait_until(HELLO, || {
            ready = kernel_sessions(&client)
                .ok()
                .and_then(|all| all.into_iter().find(|k| k.id == info.id))
                .filter(|k| k.state != KernelState::Starting);
            ready.is_some()
        });
        let ready = ready.context("the kernel is listed")?;
        if host_refused(&harness, &ready, tag)? {
            drop(client);
            return harness.stop();
        }
        ensure!(ready.state == KernelState::Idle, "the kernel is {:?}", ready.state);
        ensure!(ready.level == KernelLevel::Prompt, "Git Bash is at {:?}", ready.level);
        let mut follower = Follower::new(harness.client(ClientKind::Gui)?);
        follower.subscribe(seeded.document)?;
        let notebook = GitBash { document: seeded.document, kernel: info.id };
        let outcome = body(&mut follower, &notebook).map_err(|error| {
            let log = host_log(&harness, info.id);
            let tail: Vec<&str> = log.lines().rev().take(30).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            anyhow!("{error:#}\n--- the session host's log ---\n{}", tail.join("\n"))
        });
        let end = Request::EndKernel(pb::EndKernel { kernel_session: info.id.to_wire() });
        let _ = client.request(end);
        drop((client, follower));
        let _ = harness.stop();
        outcome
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

/// The background-output (`Output`) cells of the follower's document, with their lines.
fn background_cells(follower: &Follower) -> anyhow::Result<Vec<Vec<String>>> {
    let cells: Vec<_> = follower
        .document()?
        .cells()
        .iter()
        .filter(|c| matches!(c.kind, CellKind::Output(_)))
        .map(|c| c.id)
        .collect();
    let mut all = Vec::new();
    for cell in cells {
        let page = follower.client().fetch_output(
            console_domain::output::OutputSource::Cell(cell),
            0,
            0,
        )?;
        all.push(page.lines.iter().map(|l| l.text.text().to_owned()).collect());
    }
    Ok(all)
}

/// Scenario G (spec §18, F-009): in bash `(sleep 2; echo done) &` finishes its cell at once, and
/// two seconds later "done" lands in a background-output cell, not inside any command cell. On
/// Windows bash is Git Bash at Prompt level (its runs are unverified); elsewhere the default
/// notebook's bash at Full level.
fn g_background_output() -> anyhow::Result<()> {
    if cfg!(windows) {
        return with_git_bash("sceng", None, |follower, notebook| {
            background_job(follower, notebook.document, false)
        });
    }
    with_default_notebook("sceng", |_, follower, notebook| {
        background_job(follower, notebook.document, true)
    })
}

/// Scenario G's run in `document`, whose kernel is at Full level (`full`) or Prompt level.
fn background_job(follower: &mut Follower, document: DocumentId, full: bool) -> anyhow::Result<()> {
    let began = Instant::now();
    let run = submit(follower, document, "(sleep 2; echo done) &")?;
    let finished = follower.finished(run, RUN)?;
    let took = began.elapsed();
    ensure!(took < Duration::from_millis(1500), "the cell finished at once, not after {took:?}");
    ensure!(
        finished.verified == full,
        "a Full-level run is verified, a Prompt-level one is labelled unverified: {}",
        finished.verified
    );
    ensure!(
        matches!(finished.status, RunStatus::Succeeded | RunStatus::Unknown),
        "{:?}",
        finished.status
    );
    ensure!(
        !follower.output(run)?.iter().any(|l| l.contains("done")),
        "\"done\" is not in the command cell"
    );
    // Two seconds later the burst has its own cell.
    let mut found = false;
    let deadline = Instant::now() + Duration::from_secs(20);
    while !found && Instant::now() < deadline {
        follower.pump(Duration::from_millis(300));
        found = background_cells(follower)?.iter().flatten().any(|l| l.contains("done"));
    }
    ensure!(found, "\"done\" arrived in a background-output cell");
    Ok(())
}

/// Spec §4.2, §4.5 rule 2, §5.5: fifty Git Bash commands back to back, as a person types them
/// one after another, in a notebook whose window gave the kernel its size while it started, some
/// right before or a while after the window gave the terminal a new size (spec §7.6):
/// every one reaches bash as typed (bracketed paste only into a prompt that turned it on, never
/// a stray `[200~`), succeeds, and has exactly its own output; no prompt becomes background
/// output; and a real background job (`(sleep 1; echo done) &`) still gets a cell of its own
/// with exactly its line.
fn g_fifty_runs_back_to_back() -> anyhow::Result<()> {
    let starting = TerminalSize::new(70, 22)?;
    with_git_bash("scengf", Some(starting), |follower, notebook| {
        let sizes = [TerminalSize::new(60, 20)?, TerminalSize::new(100, 30)?];
        let mut failed = Vec::new();
        for n in 1..=50u32 {
            // The resizes (before runs 3, 5, 8, 10, …) alternate between the two sizes.
            let size = sizes[((n / 5) * 2 + u32::from(n % 5 == 3)) as usize % 2];
            match n % 5 {
                // Right before the run: the daemon applies it while bash takes or runs it.
                0 => {
                    follower.client().resize(notebook.kernel, size, true)?;
                }
                // At the idle prompt, a while before the run.
                3 => {
                    follower.client().resize(notebook.kernel, size, true)?;
                    follower.pump(Duration::from_millis(400));
                }
                _ => {}
            }
            let text = format!("echo ck-run-{n}");
            let run = submit(follower, notebook.document, &text)?;
            let finished = follower.finished(run, RUN)?;
            let output = trimmed(&follower.output(run)?.join("\n"));
            if finished.status != RunStatus::Succeeded || output != [format!("ck-run-{n}")] {
                failed.push(format!("run {n} ({text:?}): {:?} with {output:?}", finished.status));
            }
        }
        follower.pump(Duration::from_millis(1500));
        let stray = background_cells(follower)?;
        ensure!(
            failed.is_empty() && stray.is_empty(),
            "every run as typed with its own output: {failed:#?}; no prompt becomes background \
             output: {stray:?}"
        );

        let run = submit(follower, notebook.document, "(sleep 1; echo done) &")?;
        let finished = follower.finished(run, RUN)?;
        ensure!(finished.status == RunStatus::Succeeded, "{:?}", finished.status);
        let mut cells = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while cells.is_empty() && Instant::now() < deadline {
            follower.pump(Duration::from_millis(300));
            cells = background_cells(follower)?;
        }
        follower.pump(Duration::from_millis(1500));
        // bash reports the ended job before its next prompt: in the next run (K.md).
        let after = run_to_end_in(follower, notebook.document, "echo ck-after")?;
        ensure!(
            after.first().is_some_and(|line| line == "ck-after")
                && after[1..].iter().all(|line| line.starts_with("[1]+  Done")),
            "{after:?}"
        );
        let cells: Vec<Vec<String>> =
            background_cells(follower)?.iter().map(|lines| trimmed(&lines.join("\n"))).collect();
        ensure!(cells == [vec!["done".to_owned()]], "one background cell with \"done\": {cells:?}");
        Ok(())
    })
}

/// Submits `text` to `document`, waits for it to succeed, and returns its trimmed output.
fn run_to_end_in(
    follower: &mut Follower,
    document: DocumentId,
    text: &str,
) -> anyhow::Result<Vec<String>> {
    let run = submit(follower, document, text)?;
    let finished = follower.finished(run, RUN)?;
    ensure!(finished.status == RunStatus::Succeeded, "{text:?}: {:?}", finished.status);
    Ok(trimmed(&follower.output(run)?.join("\n")))
}
