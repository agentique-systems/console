//! The Linux desktop driver (spec §13.1 rule 2, §18; M3 decision 2): the real `console`, the
//! real `consoled` it starts, bash, Python and Neovim in real session hosts, on a desktop of the
//! build farm (Xvfb or a headless sway), driven through the keyboard and the mouse and read
//! through AT-SPI, as Orca reads it (spec §8.5).
//!
//! * [`atspi`] reads the window's accessibility tree over the session's accessibility bus.
//! * [`desktop`] types and clicks: XTEST (`xdotool`) on X11, `wtype` on sway; screenshots with
//!   ImageMagick or `grim`; [`x11`] closes windows and reads and owns the X selections.
//! * [`driver`] is the window as the scenarios see it (panes, cells, outputs, the editor's
//!   focus), with named checks ([`checks`]); [`procs`] finds the processes a scenario watches.
//! * [`notebook`], [`workbench`], [`iterate`] (B), [`rich`] (J), [`runbook`] (I), [`windows`] (K)
//!   and [`spike`] are the scenarios: the same list and
//!   the same checks as `tests/scenarios.ps1` and `tests/workbench.ps1` on Windows, with bash for
//!   PowerShell, and Spike I's Linux cases.
//!
//! Everything here runs only in a desktop run of the build farm, as its standard user
//! `runner` ([`desktop::Desktop::from_env`] refuses anything else): it opens windows, takes the
//! focus, types, clicks, and captures the screen (`docs/progress/wp/COMMON.md`).

pub(crate) mod atspi;
pub(crate) mod checks;
pub(crate) mod daemon;
pub(crate) mod desktop;
pub(crate) mod driver;
// The window's frame log, shared with the Windows drivers' Rust side.
#[path = "../frames/mod.rs"]
pub(crate) mod frames;
pub(crate) mod iterate;
pub(crate) mod notebook;
pub(crate) mod procs;
pub(crate) mod rich;
pub(crate) mod runbook;
pub(crate) mod scale;
pub(crate) mod spike;
pub(crate) mod windows;
pub(crate) mod workbench;
pub(crate) mod x11;

use std::path::{Path, PathBuf};

use console_protocol::Channel;

use self::driver::{Driver, Setup};

/// Runs one Linux desktop test: `drive` with a driver on a fresh channel and data directory,
/// then `held` (what only the daemon can say, asked before it is stopped), then the daemon is
/// stopped. Results go to `target/criterion/<results>`. Prints `SKIP` outside a Linux desktop
/// run of the build farm. Panics when a check failed.
pub(crate) fn run(
    results: &str,
    drive: impl FnOnce(&mut Driver) -> usize,
    held: impl FnOnce(&Channel) -> Option<Result<String, String>>,
) {
    let Some(desktop) = desktop::Desktop::from_env() else { return };
    let console = PathBuf::from(env!("CARGO_BIN_EXE_console"));
    // The window is its own program beside the CLI (ADR-117); the driver starts it directly, as
    // the child it watches.
    for program in ["console-gui", "consoled", "console-host"] {
        let path = console.with_file_name(program);
        assert!(
            path.is_file(),
            "{} is missing: build it in the same command \
             (`-p console-gui -p consoled -p console-host`)",
            path.display()
        );
    }
    let channel = Channel::new(format!("{}-{}", results.replace('-', ""), std::process::id()))
        .expect("a channel");
    let scratch = tempfile::tempdir().expect("a scratch directory");
    let out = results_dir(&console, results);
    let setup = Setup {
        exe: console.with_file_name("console-gui"),
        channel: channel.as_str().to_owned(),
        data_dir: scratch.path().join("data"),
        repo: scratch.path().join("repo"),
        out,
    };
    let stop = daemon::StopDaemon(channel.clone());
    let mut driver = Driver::new(desktop, setup).expect("the driver: the accessibility bus");
    let failed = drive(&mut driver);
    drop(driver);
    daemon::report_kernels(&channel);
    let held = held(&channel);
    if let Some(held) = &held {
        println!("output as the daemon holds it: {held:?}");
    }
    drop(stop);
    assert_eq!(failed, 0, "{failed} check(s) failed: see the CHECK lines above");
    if let Some(Err(why)) = held {
        panic!("the daemon's copy of the output is wrong: {why}");
    }
}

/// `target/criterion/<name>`: where `remote run` collects JSON results from.
fn results_dir(console: &Path, name: &str) -> PathBuf {
    let target = console.parent().and_then(Path::parent).expect("target/<profile>/console");
    target.join("criterion").join(name)
}
