//! Spike S in the window (spec §1.5 M-06, §19.2; M3 plan decision 12): two notebooks, of 1,000
//! and of 10,000 cells with 100 output lines each (1,000,000 in the larger), written into the
//! daemon's store before it starts (`console_benchmarks::fixture`), scrolled with the mouse
//! wheel in the real window, the real daemon behind it, while the window's frame timer
//! (`console_ui::profile`, built with `--features console-ui/profile`) records the CPU time of
//! every frame. Linux: `tests/linux/scale.rs` (XTEST, AT-SPI, X screen copies); Windows:
//! `tests/workbench.ps1 -Scenario S` (SendInput, UI Automation, desktop copies), summarised here.
//!
//! Each notebook: the wheel up from its end, "Go to the start of the notebook", the wheel down
//! from its start, and the screen probe (one notch to the pane's pixels changing). Reported:
//! the frames of each part against M-06 (p95 ≤ 16.7 ms, none over 50 ms), the large notebook's
//! against the small one's (flat), the window's memory.
//!
//! Only on an EC2 desktop builder, as its standard user (it opens windows, takes the focus, and
//! sends input; see `tests/scenarios.rs`):
//!
//! ```text
//! xtask remote run --os linux-arm64 --desktop --direct-nextest \
//!     --prepare "build --profile bench -p consoled -p console-host" -- nextest run \
//!     --cargo-profile bench --config-file apps/console/tests/scenarios.nextest.toml \
//!     -p console -p console-gui --features console-ui/profile --run-ignored only \
//!     --no-capture the_scale_on_a_desktop
//! ```
//!
//! (`--os windows --desktop` alike, with `--prepare "build --profile bench -p consoled -p
//! console-host"`; `--desktop --gpu` on Windows for real graphics hardware.)

/// Ignored unless asked for; see the top of this file.
#[test]
#[ignore] // STATUS: opens windows and sends input: only on an EC2 desktop builder (see the top of this file)
fn the_scale_on_a_desktop() {
    real::run();
}

#[cfg(target_os = "linux")]
#[allow(dead_code)] // Each test target uses its part of the driver.
mod linux;

#[cfg(windows)]
#[allow(dead_code)] // Each test target uses its part of the log reader.
mod frames;

#[cfg(target_os = "linux")]
mod real {
    pub(super) fn run() {
        super::linux::run("m3-17s", super::linux::scale::run, |_| None);
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod real {
    pub(super) fn run() {
        eprintln!("SKIP: the desktop scenarios run on Windows and Linux desktops only");
    }
}

#[cfg(windows)]
mod real {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::Duration;

    use console_benchmarks::fixture::{Notebook, write_notebook};
    use console_client::{Client, ClientOptions};
    use console_platform::dirs::Dirs;
    use console_protocol::Channel;
    use console_protocol::common::handshake::ClientKind;

    use super::frames::{self, LOG_VAR};

    /// The only account the run takes place under: the standard user of the EC2 desktop
    /// builders.
    const DESKTOP_USER: &str = "console-runner";
    /// The two notebooks: name, cells; 100 output lines each cell.
    const NOTEBOOKS: [(&str, usize); 2] = [("Scale 1k", 1_000), ("Scale 10k", 10_000)];

    pub(super) fn run() {
        let user = std::env::var("USERNAME").unwrap_or_default();
        assert!(
            user.eq_ignore_ascii_case(DESKTOP_USER),
            "refusing to run as {user:?}: the scenario opens windows, takes the focus and sends \
             input; it runs only as {DESKTOP_USER} on an EC2 desktop builder"
        );
        let console = PathBuf::from(env!("CARGO_BIN_EXE_console"));
        for program in ["console-gui.exe", "consoled.exe", "console-host.exe"] {
            let path = console.with_file_name(program);
            assert!(path.is_file(), "{} is missing: build it in the same command", path.display());
        }
        install_pinned_conpty(&console);
        let channel = Channel::new(format!("m317s-{}", std::process::id())).expect("a channel");
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let data_dir = scratch.path().join("data");
        let repo = scratch.path().join("repo");
        std::fs::create_dir_all(&repo).expect("the scenario's directory");
        let target = console.parent().and_then(Path::parent).expect("target/<profile>/console.exe");
        let out = target.join("criterion").join("m3-17s");
        std::fs::create_dir_all(out.join("logs")).expect("the results directory");

        let root = consoled::store_root(&Dirs::under_root(&data_dir, &channel).data);
        let at = (frames::now_ms() as u64).saturating_sub(24 * 3_600_000);
        let mut views = Vec::new();
        for (name, cells) in NOTEBOOKS {
            let started = std::time::Instant::now();
            let notebook = Notebook { name: name.to_owned(), cells, lines_per_cell: 100 };
            let written = write_notebook(&root, &notebook, at).expect("the notebook is written");
            println!(
                "fixture {name}: {cells} cells, {} lines, {:.1} MB in {:.1} s",
                written.lines,
                written.bytes as f64 / 1e6,
                started.elapsed().as_secs_f64()
            );
            views.push(format!("{}={}={}", written.view, name, cells - 1));
        }

        let log = out.join("logs").join("frames.log");
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("workbench.ps1");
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
            .args(["-Scenario", "S"])
            .args(["-ScaleViews", &views.join(",")])
            .env(LOG_VAR, &log)
            .status();
        stop_daemon(&channel);
        summarise(&out, &log);
        let status = status.expect("powershell.exe starts");
        let results = std::fs::read_to_string(out.join("results.json")).unwrap_or_default();
        println!("results ({}):\n{results}", out.display());
        assert!(status.success(), "the scale scenario failed: {status}");
    }

    /// The frames of each part the script noted (`phases.txt`: name, start, end in ms since the
    /// Unix epoch), against M-06 and the small notebook's.
    fn summarise(out: &Path, log: &Path) {
        let all = frames::read(log);
        println!("the window's frame log: {} frames", all.len());
        let phases = std::fs::read_to_string(out.join("phases.txt")).unwrap_or_default();
        let mut scrolls = Vec::new();
        for line in phases.lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            let [part, from, to] = fields[..] else { continue };
            let (Ok(from), Ok(to)) = (from.parse::<u128>(), to.parse::<u128>()) else { continue };
            let stats = frames::stats(&all, from, to);
            println!("frames, {part}: {stats}");
            println!(
                "TARGET {} M-06 (CPU frame time), {part}: p95 {:.2} ms, max {:.2} ms",
                if stats.meets_m06() { "met" } else { "NOT met" },
                stats.p95,
                stats.max
            );
            if part.contains("wheel") {
                scrolls.push((part.to_owned(), stats));
            }
        }
        for kind in ["up from the end", "down from the start"] {
            let find = |name: &str| {
                scrolls.iter().find(|(p, _)| p.starts_with(name) && p.contains(kind)).map(|s| &s.1)
            };
            if let (Some(small), Some(large)) = (find("Scale 1k:"), find("Scale 10k:")) {
                let flat = large.p95 <= small.p95 * 1.5 + 1.0;
                println!(
                    "TARGET {} M-06 flat from 1,000 to 10,000 cells, the wheel {kind}: p95 {:.2} \
                     ms against {:.2} ms",
                    if flat { "met" } else { "NOT met" },
                    large.p95,
                    small.p95
                );
            }
        }
    }

    /// Puts the pinned ConPTY pair beside the session host, as an installation does (spec
    /// §13.2).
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

    fn stop_daemon(channel: &Channel) {
        let options = ClientOptions::new(channel.clone(), ClientKind::Cli);
        match Client::connect(&options) {
            // The fixture's daemon; the builder is disposable.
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
