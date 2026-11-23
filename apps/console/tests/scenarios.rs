//! The acceptance scenarios of the notebook window on a real desktop (spec §18 A, C, D, E, F;
//! on Linux also G, O and R): the real `console`, the real `consoled` it starts, the default
//! profile's kernel in a real session host, Python and Neovim, driven through the keyboard and
//! the mouse.
//!
//! * **Windows:** a PowerShell 7 kernel, read through UI Automation by `tests/scenarios.ps1`.
//! * **Linux:** the login shell (bash on the farm's builders), read through AT-SPI and driven
//!   through XTEST by the driver in `tests/linux` (X11, or Scenario A alone on sway). The second
//!   test, `the_text_input_on_a_desktop`, is Spike I's Linux cases (`tests/linux/spike.rs`).
//!
//! # Where it runs
//!
//! Only on an EC2 desktop builder, as its standard user (`console-runner` on Windows, `runner`
//! on Linux): it opens windows, takes the focus, types, clicks, and captures the window
//! (`docs/progress/wp/COMMON.md`, "The machine is in use by a person"). It is ignored unless
//! asked for, and it refuses any other user:
//!
//! ```text
//! xtask remote run --os windows --desktop --direct-nextest --prepare "xtask conpty" --wp M1-08 -- \
//!     nextest run \
//!     --config-file apps/console/tests/scenarios.nextest.toml -p console -p console-gui \
//!     -p consoled -p console-host --run-ignored only --no-capture the_notebook_window
//! xtask remote run --os linux-arm64 --desktop [--sway] --direct-nextest \
//!     --prepare "build -p console-gui -p consoled -p console-host" -- \
//!     nextest run --config-file apps/console/tests/scenarios.nextest.toml -p console \
//!     --run-ignored only --no-capture the_notebook_window
//! ```
//!
//! (`-p console-gui -p consoled -p console-host` builds the window, the daemon and the session
//! host next to `console`,
//! where the window starts them from; the config file lets the run take minutes; `xtask conpty`
//! installs the pinned ConPTY that a release package carries, spec §5.3.) On Windows, Scenario G
//! needs a bash kernel and runs in `crates/console-ui/examples/m1_scenarios`.
//!
//! The second test, `the_rich_output_on_a_desktop`, is Scenario J in the window
//! (`tests/scenarios.ps1 -Scenario J`, spec §9.1–§9.5): `console show results.csv` in PowerShell
//! is a table attached to that run, sorted by a click on a header and by the keyboard and copied
//! as tab-separated text, its fallback text found by find; an image is decoded and shown; a
//! broken image, an image over 50 megapixels, and an invalid payload are error items showing
//! their fallback text while the window and the daemon go on; a CSV output offers its table
//! view, and JSON over the cell cap offers none. Its screenshots are `j-1-table`, `j-2-sorted`,
//! `j-3-error`, `j-4-rendered`:
//!
//! ```text
//! xtask remote run --os windows --gpui --desktop --direct-nextest --prepare "xtask conpty" \
//!     --wp M3-12 -- nextest run \
//!     --config-file apps/console/tests/scenarios.nextest.toml -p console -p console-gui \
//!     -p consoled -p console-host --run-ignored only --no-capture the_rich_output_on_a_desktop
//! ```
//!
//! The third test, `the_runbook_on_a_desktop`, is Scenario I in the window
//! (`tests/scenarios.ps1 -Scenario I`, spec §3.6, §3.7): `console runbook open` in the window's
//! kernel opens a runbook of three pwsh blocks in a view the window shows by itself, nothing run;
//! Run all lists the three commands first, then runs them and stops at the second, which fails.
//! Its screenshots are `i-1-open`, `i-2-confirm`, `i-3-stopped`:
//!
//! ```text
//! xtask remote run --os windows --gpui --desktop --direct-nextest --prepare "xtask conpty" \
//!     --wp M3-10 -- nextest run \
//!     --config-file apps/console/tests/scenarios.nextest.toml -p console -p console-gui \
//!     -p consoled -p console-host --run-ignored only --no-capture the_runbook_on_a_desktop
//! ```
//!
//! The fourth test, `the_two_windows_on_a_desktop`, is Scenario K (`tests/scenarios.ps1
//! -Scenario K` on Windows, `tests/linux/windows.rs` on Linux; spec §4.6, §7.6, §10.4, F-032):
//! *New window* opens a second window of the same process on the same notebook; keys from both
//! windows reach one live cell once each, in order; the terminal size follows the window that
//! typed last (`$Host.UI.RawUI.WindowSize`, `stty size`), the other letterboxes or clips; finished
//! output wraps per window; the other window says another one is typing; after *Quit* both
//! windows come back. Its screenshots are `k-1-two-windows`, `k-2-size-follows`, `k-3-restored`:
//!
//! ```text
//! xtask remote run --os windows --gpui --desktop --direct-nextest --prepare "xtask conpty" \
//!     --wp M3-15 -- nextest run \
//!     --config-file apps/console/tests/scenarios.nextest.toml -p console -p console-gui \
//!     -p consoled -p console-host --run-ignored only --no-capture the_two_windows_on_a_desktop
//! xtask remote run --os linux-arm64 --gpui --desktop --direct-nextest \
//!     --prepare "build -p console-gui -p consoled -p console-host" --wp M3-15 -- \
//!     nextest run --config-file apps/console/tests/scenarios.nextest.toml -p console \
//!     --run-ignored only --no-capture the_two_windows_on_a_desktop
//! ```
//!
//! The run uses a channel and a data directory of its own: a fresh install for Scenario A. On
//! Windows the script starts `console.exe` through the desktop's shell, as a person does: a test
//! process is inside a job object that forbids breakaway (the scheduled task's of a desktop run,
//! and cargo's), so a daemon or session host started from inside it would be refused
//! (`SpawnError::BreakawayRefused`, spec §6.3, §6.8). The window then starts the daemon as it
//! would for a person. At the end that daemon is stopped through the channel (`stop_daemon`), on
//! every way out of the test; the desktop builder logs its user off after the run.

#[cfg(target_os = "linux")]
#[allow(dead_code)] // Each test target uses its part of the driver.
mod linux;

/// Ignored unless asked for; see the top of this file.
#[test]
#[ignore] // STATUS: opens windows and sends input: only on an EC2 desktop builder (see the top of this file)
fn the_notebook_window_on_a_desktop() {
    real::run("", "m1-08");
}

/// Scenario J in the window; ignored unless asked for, see the top of this file.
#[test]
#[ignore] // STATUS: opens windows and sends input: only on an EC2 desktop builder (see the top of this file)
fn the_rich_output_on_a_desktop() {
    real::run("J", "m3-12");
}

/// Scenario I in the window; ignored unless asked for, see the top of this file.
#[test]
#[ignore] // STATUS: opens windows and sends input: only on an EC2 desktop builder (see the top of this file)
fn the_runbook_on_a_desktop() {
    real::run("I", "m3-10");
}

/// Scenario K in two windows of one window process; ignored unless asked for, see the top of
/// this file.
#[test]
#[ignore] // STATUS: opens windows and sends input: only on an EC2 desktop builder (see the top of this file)
fn the_two_windows_on_a_desktop() {
    real::run("K", "m3-15");
}

/// Spike I on Linux (spec §19.2, `docs/progress/spikes/I.md`): dead keys and AltGr (de, pl, sv),
/// IBus composition, modifier sides, CLIPBOARD and PRIMARY, the editor through AT-SPI. Ignored
/// unless asked for, see the top of this file. On Windows Spike I is
/// `crates/console-ui/examples/text_input.rs`.
#[test]
#[ignore] // STATUS: opens windows and sends input: only on an EC2 desktop builder (see the top of this file)
fn the_text_input_on_a_desktop() {
    real::text_input();
}

#[cfg(not(any(windows, target_os = "linux")))]
mod real {
    pub(super) fn run(_scenario: &str, _results: &str) {
        eprintln!("SKIP: the desktop scenarios run on Windows and Linux desktops only");
    }

    pub(super) fn text_input() {
        eprintln!("SKIP: Spike I's window cases run on Linux desktops only");
    }
}

#[cfg(target_os = "linux")]
mod real {
    use super::linux;
    use super::linux::notebook::{R_KERNELS, R_TICKS, r_loop};

    pub(super) fn run(scenario: &str, results: &str) {
        if scenario == "J" || scenario == "I" {
            // Scenarios J's and I's Linux drivers come with the Linux exit evidence (M3-18).
            eprintln!("SKIP: Scenario {scenario} has no Linux desktop driver yet");
            return;
        }
        if scenario == "K" {
            linux::run(results, linux::windows::run, |_| None);
            return;
        }
        linux::run(results, linux::notebook::run, |channel| {
            // Scenario R runs only on X11; its loops are what the daemon must hold whole.
            if std::env::var("CONSOLE_DESKTOP").as_deref() != Ok("x11") {
                return None;
            }
            let loops: Vec<(String, String)> =
                (1..=R_KERNELS).map(|n| (r_loop(n), format!("r{n}"))).collect();
            Some(linux::daemon::loops_output(channel, &loops, R_TICKS))
        });
    }

    pub(super) fn text_input() {
        linux::run("m3-03-i", linux::spike::run, |_| None);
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

    pub(super) fn text_input() {
        eprintln!("SKIP: Spike I on Windows is crates/console-ui/examples/text_input.rs");
    }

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
        let channel = Channel::new(format!("m108-{}", std::process::id())).expect("a channel");
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let data_dir = scratch.path().join("data");
        let repo = scratch.path().join("repo");
        let out = results_dir(&console, results);
        std::fs::create_dir_all(out.join("logs")).expect("the results directory");
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("scenarios.ps1");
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
            .args(if scenario.is_empty() { Vec::new() } else { vec!["-Scenario", scenario] })
            .status();
        // Whatever happened, the daemon this run started is stopped.
        drop(daemon);
        let status = status.expect("powershell.exe starts");
        let results = std::fs::read_to_string(out.join("results.json")).unwrap_or_default();
        println!("results ({}):\n{results}", out.display());
        assert!(status.success(), "the scenarios failed: {status}");
    }

    /// `target/criterion/<results>`: where `remote run` collects JSON results from.
    fn results_dir(console: &Path, results: &str) -> PathBuf {
        let target = console.parent().and_then(Path::parent).expect("target/<profile>/console.exe");
        target.join("criterion").join(results)
    }

    fn stop_daemon(channel: &Channel) {
        let options = ClientOptions::new(channel.clone(), ClientKind::Cli);
        match Client::connect(&options) {
            // The kernels of this run end with it: the builder is disposable.
            Ok(client) => {
                if let Err(error) = client.stop_daemon(true) {
                    eprintln!("stopping the daemon failed: {error}");
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            Err(error) => eprintln!("no daemon to stop: {error}"),
        }
    }
}
