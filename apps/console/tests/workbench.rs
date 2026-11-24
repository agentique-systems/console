//! The workbench on a real desktop (spec §3.1, §3.9, §3.10, §10.4; Scenarios L and M): the real
//! `console`, the real `consoled` it starts, two kinds of kernel in real session hosts, driven
//! through the keyboard and the mouse. On Windows PowerShell 7 and Git Bash, read through UI
//! Automation by `tests/workbench.ps1`; on Linux bash and PowerShell 7, read through AT-SPI and
//! driven through XTEST by `tests/linux/workbench.rs` (the same checks; see `tests/scenarios.rs`
//! for the Linux command line).
//!
//! What it checks: two notebooks side by side (PowerShell and Git Bash, created from the "New
//! notebook" dialog), a program's clipboard write (spec §12.2: the question's bar that takes
//! no focus, type-ahead that answers nothing, Shift+F6 to it, Tab and Enter deny, a click on
//! Allow within the grace time answers nothing and one after it allows once for the kernel
//! session, the builder's clipboard read back), resizing by keyboard, Scenario M (`exit`, then
//! *Restart kernel*: the "Kernel restarted" cell, execution numbers from 1, the last working
//! directory; the new kernel session asks again and Ctrl+Shift+F6 from its running program
//! reaches the question, Alt+A allows), Scenario L
//! (closing a view with an exclusive and a shared kernel: the dialog lists them, *Keep running*
//! leaves the exclusive one detached), a GUI restart that restores the layout and the
//! focused pane, and the keyboard alone (spec §3.1, §8.3, §8.5, F-018: the command palette, a
//! workspace and a view created from it, notebooks with two profiles, a split, focus moves, a
//! resize, a command, a running program entered and left, "Send the next key to the program",
//! a view closed through its dialog, and a keymap file's notice and keys). Screenshots of each
//! step are saved.
//!
//! The second test, `the_workflow_on_a_desktop`, is Scenario W: the realistic workflow of spec
//! §17 M2 (an API server, a test loop, a plain shell, and notes in four notebooks) across a
//! close and reopen of the window and a kill of the daemon (`tests/workbench.ps1 -Scenario W`).
//! The third, `the_flood_on_a_desktop`, is the window's part of Scenario H, the huge output
//! (`-Scenario H`). The fourth, `the_iteration_on_a_desktop`, is Scenario B and the notes of F-025
//! (`-Scenario B`): a fixture crate's `cargo test` fails, the cell is edited to `cargo test parser`
//! and run in place, the earlier run is shown from the run history, the two runs are compared;
//! a Markdown cell is inserted, rendered, edited and moved.
//!
//! # Where it runs
//!
//! Only on an EC2 desktop builder, as its standard user `console-runner`, for the reasons and in
//! the way `tests/scenarios.rs` describes (it opens windows, takes the focus, types, clicks, and
//! captures the window). It is ignored unless asked for, and it refuses any other user:
//!
//! ```text
//! xtask remote run --os windows --desktop --direct-nextest --prepare "xtask conpty" --wp M2-04 -- \
//!     nextest run \
//!     --config-file apps/console/tests/scenarios.nextest.toml -p console -p console-gui \
//!     -p consoled -p console-host --run-ignored only --no-capture --no-fail-fast the_workbench_on_a_desktop
//! ```

/// Ignored unless asked for; see the top of this file.
#[test]
#[ignore] // STATUS: opens windows and sends input: only on an EC2 desktop builder (see the top of this file)
fn the_workbench_on_a_desktop() {
    real::run("", "m2-03");
}

/// Scenario W; ignored unless asked for, see the top of this file.
#[test]
#[ignore] // STATUS: opens windows and sends input: only on an EC2 desktop builder (see the top of this file)
fn the_workflow_on_a_desktop() {
    real::run("W", "m2-10");
}

/// Scenario H in the window: a flood of `CONSOLE_FLOOD_MB` MB (default 1000), collapse with head
/// and tail, "earlier output removed", search near the end, typing in another notebook; ignored
/// unless asked for, see the top of this file.
#[test]
#[ignore] // STATUS: opens windows and sends input: only on an EC2 desktop builder (see the top of this file)
fn the_flood_on_a_desktop() {
    real::run("H", "m2-10h");
}

/// Scenario B and Markdown cells in the window; ignored unless asked for, see the top of this
/// file. The kernel runs the builder's own `cargo` (`CARGO_HOME`, `RUSTUP_HOME`).
#[test]
#[ignore] // STATUS: opens windows and sends input: only on an EC2 desktop builder (see the top of this file)
fn the_iteration_on_a_desktop() {
    real::run("B", "m3-09b");
}

#[cfg(target_os = "linux")]
#[allow(dead_code)] // Each test target uses its part of the driver.
mod linux;

#[cfg(windows)]
#[allow(dead_code)] // Each test target uses its part of the log reader.
mod frames;

#[cfg(not(any(windows, target_os = "linux")))]
mod real {
    pub(super) fn run(_scenario: &str, _results: &str) {
        eprintln!("SKIP: the desktop scenarios run on Windows and Linux desktops only");
    }
}

/// Linux: the same scenarios through AT-SPI and XTEST (`tests/linux/workbench.rs`), with bash and
/// PowerShell 7 for PowerShell and Git Bash. Scenario B is `tests/linux/iterate.rs`.
#[cfg(target_os = "linux")]
mod real {
    use super::linux;
    use super::linux::workbench::W_LOOP;

    pub(super) fn run(scenario: &str, results: &str) {
        if scenario == "B" {
            linux::run(results, linux::iterate::run, |_| None);
            return;
        }
        let flood_mb = flood_mb();
        let scenario = scenario.to_owned();
        let held = scenario.clone();
        linux::run(
            results,
            move |driver| linux::workbench::run(driver, &scenario, flood_mb),
            move |channel| match held.as_str() {
                "W" => Some(linux::daemon::workflow_output(channel, W_LOOP, 200)),
                "H" => Some(linux::daemon::flood_output(
                    channel,
                    &format!("python3 flood.py {flood_mb}"),
                    flood_mb,
                )),
                _ => None,
            },
        );
    }

    /// The size of Scenario H's flood in MB: `CONSOLE_FLOOD_MB`, else 1000 (spec §18 H: 1 GB).
    fn flood_mb() -> u64 {
        std::env::var("CONSOLE_FLOOD_MB").ok().and_then(|mb| mb.parse().ok()).unwrap_or(1000)
    }
}

#[cfg(windows)]
mod real {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::Duration;

    use console_client::{Client, ClientOptions};
    use console_domain::history::HistoryQuery;
    use console_domain::ids::RunId;
    use console_domain::output::{OutputSize, OutputSource};
    use console_protocol::Channel;
    use console_protocol::common::handshake::ClientKind;

    /// The only account the run takes place under: the standard user of the EC2 desktop
    /// builders.
    const DESKTOP_USER: &str = "console-runner";

    /// Stops the daemon of this run's channel when dropped: on every way out of the test.
    struct StopDaemon(Channel);

    impl Drop for StopDaemon {
        fn drop(&mut self) {
            stop_daemon(&self.0);
        }
    }

    /// Runs `tests/workbench.ps1` for `scenario` (empty: the workbench scenarios) and keeps its
    /// results under `target/criterion/<results>`.
    pub(super) fn run(scenario: &str, results: &str) {
        let user = std::env::var("USERNAME").unwrap_or_default();
        assert!(
            user.eq_ignore_ascii_case(DESKTOP_USER),
            "refusing to run as {user:?}: the scenarios open windows, take the focus and send \
             input; they run only as {DESKTOP_USER} on an EC2 desktop builder"
        );
        let console = PathBuf::from(env!("CARGO_BIN_EXE_console"));
        for program in ["console-gui.exe", "consoled.exe", "console-host.exe"] {
            let path = console.with_file_name(program);
            assert!(
                path.is_file(),
                "{} is missing: build it in the same command \
                 (`-p console-gui -p consoled -p console-host`)",
                path.display()
            );
        }
        install_pinned_conpty(&console);
        let channel = Channel::new(format!("{}-{}", results.replace('-', ""), std::process::id()))
            .expect("a channel");
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let data_dir = scratch.path().join("data");
        let repo = scratch.path().join("repo");
        let out = results_dir(&console, results);
        std::fs::create_dir_all(out.join("logs")).expect("the results directory");
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("workbench.ps1");
        let daemon = StopDaemon(channel.clone());
        // The window's frame log, for a build with console-ui's feature `profile`.
        let frame_log = out.join("logs").join("frames.log");

        let status = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-File"])
            .arg(&script)
            .arg("-Exe")
            .arg(&console)
            .args(["-Channel", channel.as_str()])
            .arg("-DataDir")
            .arg(&data_dir)
            .arg("-Repo")
            .arg(&repo)
            .arg("-Out")
            .arg(&out)
            .args(["-Scenario", scenario])
            .args(["-FloodMb", &flood_mb()])
            // Scenario B's kernel uses the toolchain this test was built with.
            .args(["-CargoHome", &std::env::var("CARGO_HOME").unwrap_or_default()])
            .args(["-RustupHome", &std::env::var("RUSTUP_HOME").unwrap_or_default()])
            .env(super::frames::LOG_VAR, &frame_log)
            .status();
        let frames = super::frames::read(&frame_log);
        if !frames.is_empty() {
            println!("the window's frames, five seconds a line:");
            for line in super::frames::timeline(&frames, 5_000) {
                println!("  {line}");
            }
        }
        // The daemon is asked what it holds before it is stopped: the exclusive kernel of
        // Scenario L kept running (spec §3.10).
        report_kernels(&channel);
        // What the window cannot read through UI Automation, only the daemon holds whole: the
        // output of the cells that Scenarios W and H are about.
        let held = match scenario {
            "W" => Some(workflow_output(&channel)),
            "H" => Some(flood_output(&channel, flood_mb().parse().unwrap_or(1000))),
            _ => None,
        };
        if let Some(held) = &held {
            println!("output as the daemon holds it: {held:?}");
        }
        drop(daemon);
        let status = status.expect("powershell.exe starts");
        let results = std::fs::read_to_string(out.join("results.json")).unwrap_or_default();
        println!("results ({}):\n{results}", out.display());
        assert!(status.success(), "the workbench scenarios failed: {status}");
        if let Some(Err(why)) = held {
            panic!("the daemon's copy of the output is wrong: {why}");
        }
    }

    /// Puts the pinned ConPTY pair beside the session host, as an installation does: an
    /// optimised build loads it only from there (spec §13.2), a debug build also from the
    /// developer cache (`--prepare "xtask conpty"`, or a builder's image).
    fn install_pinned_conpty(console: &Path) {
        use console_pty::pin;
        let (Some(files), Some(root)) = (pin::for_host(), pin::dev_cache_root()) else { return };
        let (from, Some(dir)) = (pin::dir_under(&root, files), console.parent()) else { return };
        if !from.is_dir() {
            return;
        }
        let to = pin::dir_under(dir, files);
        std::fs::create_dir_all(&to).expect("the ConPTY directory beside the programs");
        for name in [pin::DLL_NAME, pin::HOST_NAME] {
            if !to.join(name).is_file() {
                std::fs::copy(from.join(name), to.join(name)).expect("the pinned ConPTY copied");
            }
        }
    }

    /// How many ticks the test loop of Scenario W (`tests/workbench.ps1`) makes.
    const WORKFLOW_TICKS: u64 = 200;

    /// Scenario W: the test loop's output as the daemon holds it has every tick, once, in order,
    /// each answered 200: nothing was lost or repeated across the two restarts.
    fn workflow_output(channel: &Channel) -> Result<String, String> {
        let client = client(channel).ok_or_else(|| "no daemon to ask".to_owned())?;
        let run = run_of(&client, ".\\loop.ps1")?;
        let (lines, size) = served(&client, run, 0)?;
        let mut expected = 1_u64;
        for line in lines.iter().map(|line| line.trim()).filter(|line| !line.is_empty()) {
            let prefix = format!("tick {expected} 200 ");
            if !line.starts_with(&prefix) {
                return Err(format!("{line:?} where a line starting {prefix:?} belongs"));
            }
            expected += 1;
        }
        if expected - 1 != WORKFLOW_TICKS {
            return Err(format!("{} tick lines, {WORKFLOW_TICKS} expected", expected - 1));
        }
        Ok(format!(
            "{} lines (size {} lines from line {}): ticks 1 to {WORKFLOW_TICKS}, each once, in order, all answered 200",
            lines.len(),
            size.lines,
            size.first_line
        ))
    }

    /// Scenario H: the flood's output as the daemon holds it: all of it was counted, the
    /// retention removed lines from the front when the flood passed the surface's budget, and
    /// the last lines (the needle 100 lines before the end, the closing line) are there.
    fn flood_output(channel: &Channel, flood_mb: u64) -> Result<String, String> {
        let client = client(channel).ok_or_else(|| "no daemon to ask".to_owned())?;
        let run = run_of(&client, "python flood.py")?;
        let size = client
            .fetch_output(OutputSource::Run(run), 0, 1)
            .map_err(|error| format!("fetch: {error}"))?
            .size;
        let sent = flood_mb * 1_000_000 / 80 + 1;
        if size.lines < sent {
            return Err(format!("{} lines held, {sent} written", size.lines));
        }
        let (tail, _) = served(&client, run, size.lines.saturating_sub(300))?;
        let needle = tail.iter().any(|line| line.starts_with("needle-near-the-end "));
        let done = tail.iter().any(|line| line.starts_with("flood-done "));
        if !(needle && done) {
            return Err(format!("the last lines lack the needle ({needle}) or the end ({done})"));
        }
        Ok(format!(
            "{} lines counted ({sent} written), {} bytes, first kept line {}: the needle and the closing line are there",
            size.lines, size.bytes, size.first_line
        ))
    }

    /// The run of the daemon's history whose command starts with `command`.
    fn run_of(client: &Client, command: &str) -> Result<RunId, String> {
        let mut after = None;
        loop {
            let page = client
                .query_history(&HistoryQuery::default(), after, 0)
                .map_err(|error| format!("history: {error}"))?;
            if let Some(entry) = page.entries.iter().find(|entry| entry.text.starts_with(command)) {
                return Ok(entry.run);
            }
            match page.entries.last() {
                Some(last) if page.more => after = Some(last.run),
                _ => return Err(format!("no run of {command:?} in the history")),
            }
        }
    }

    /// The lines of a run's output from `from` (or the first one kept), as the daemon serves
    /// them, and the output's size.
    fn served(client: &Client, run: RunId, from: u64) -> Result<(Vec<String>, OutputSize), String> {
        let mut lines = Vec::new();
        let mut next = from;
        loop {
            let page = client
                .fetch_output(OutputSource::Run(run), next, 0)
                .map_err(|error| format!("fetch: {error}"))?;
            if page.lines.is_empty() {
                return Ok((lines, page.size));
            }
            next = page.first_line + page.lines.len() as u64;
            lines.extend(page.lines.iter().map(|line| line.text.text().to_owned()));
            if next >= page.size.lines {
                return Ok((lines, page.size));
            }
        }
    }

    /// The size of Scenario H's flood in MB: `CONSOLE_FLOOD_MB`, else 1000 (spec §18 H: 1 GB).
    fn flood_mb() -> String {
        std::env::var("CONSOLE_FLOOD_MB").unwrap_or_else(|_| "1000".to_owned())
    }

    /// `target/criterion/<name>`: where `remote run` collects JSON results from.
    fn results_dir(console: &Path, name: &str) -> PathBuf {
        let target = console.parent().and_then(Path::parent).expect("target/<profile>/console.exe");
        target.join("criterion").join(name)
    }

    fn client(channel: &Channel) -> Option<Client> {
        let options = ClientOptions::new(channel.clone(), ClientKind::Cli);
        Client::connect(&options).ok()
    }

    fn report_kernels(channel: &Channel) {
        let Some(client) = client(channel) else {
            eprintln!("no daemon to ask about its kernels");
            return;
        };
        match client.list_kernel_sessions() {
            Ok(kernels) => {
                let live = kernels.iter().filter(|k| k.state.is_live()).count();
                println!("kernel sessions: {} held, {live} live", kernels.len());
            }
            Err(error) => eprintln!("listing kernel sessions failed: {error}"),
        }
    }

    fn stop_daemon(channel: &Channel) {
        match client(channel) {
            // The kernels of this run end with it: the builder is disposable.
            Some(client) => {
                if let Err(error) = client.stop_daemon(true) {
                    eprintln!("stopping the daemon failed: {error}");
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            None => eprintln!("no daemon to stop"),
        }
    }
}
