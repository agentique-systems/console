//! The workbench on a real Windows desktop (spec §3.1, §3.9, §3.10, §10.4; Scenarios L and M):
//! the real `console.exe`, the real `consoled.exe` it starts, PowerShell 7 and Git Bash kernels
//! in real session hosts, driven through the keyboard and the mouse and read through UI
//! Automation by `tests/workbench.ps1`.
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
//! (`-Scenario H`).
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
//!     --config-file apps/console/tests/scenarios.nextest.toml -p console -p consoled \
//!     -p console-host --run-ignored only --no-capture --no-fail-fast the_workbench_on_a_desktop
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

#[cfg(not(windows))]
mod real {
    pub(super) fn run(_scenario: &str, _results: &str) {
        eprintln!("SKIP: the desktop scenarios run on Windows (UI Automation) only");
    }
}

#[cfg(windows)]
mod real {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::Duration;

    use console_client::{Client, ClientOptions};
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
        for program in ["consoled.exe", "console-host.exe"] {
            let path = console.with_file_name(program);
            assert!(
                path.is_file(),
                "{} is missing: build it in the same command (`-p consoled -p console-host`)",
                path.display()
            );
        }
        let channel = Channel::new(format!("{}-{}", results.replace('-', ""), std::process::id()))
            .expect("a channel");
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let data_dir = scratch.path().join("data");
        let repo = scratch.path().join("repo");
        let out = results_dir(&console, results);
        std::fs::create_dir_all(out.join("logs")).expect("the results directory");
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("workbench.ps1");
        let daemon = StopDaemon(channel.clone());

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
            .status();
        // The daemon is asked what it holds before it is stopped: the exclusive kernel of
        // Scenario L kept running (spec §3.10).
        report_kernels(&channel);
        drop(daemon);
        let status = status.expect("powershell.exe starts");
        let results = std::fs::read_to_string(out.join("results.json")).unwrap_or_default();
        println!("results ({}):\n{results}", out.display());
        assert!(status.success(), "the workbench scenarios failed: {status}");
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
