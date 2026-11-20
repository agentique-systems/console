//! M-02 and M-03 (spec §1.5) on a real Windows desktop: the time from a key event to the screen
//! showing the character, in Console's input editor and in a live cell, measured by
//! `crates/console-ui/examples/m1_scenarios/latency.ps1` against the real `console.exe` and the
//! daemon and session host it starts.
//!
//! Like `apps/console/tests/scenarios.rs` (Scenarios A, C, D, E, F on the same desktop) it runs
//! only on an EC2 desktop builder as `console-runner`, and is ignored unless asked for:
//!
//! ```text
//! xtask remote run --os windows --gpui --desktop --direct-nextest --prepare "xtask conpty" \
//!     --wp M1-11 -- nextest run --config-file apps/console/tests/scenarios.nextest.toml \
//!     --cargo-profile bench -p console -p consoled -p console-host -p console-integration-tests \
//!     --run-ignored only --no-capture the_latency_on_a_desktop
//! ```
//!
//! The build profile is the optimised one (`--cargo-profile bench`) so that the numbers are
//! those of an optimised build; the results carry it. The numbers are indicative: a builder has
//! no GPU.

/// Ignored unless asked for; see the top of this file.
#[test]
#[ignore] // STATUS: opens windows and sends input: only on an EC2 desktop builder (see the top of this file)
fn the_latency_on_a_desktop() {
    real::run();
}

#[cfg(not(windows))]
mod real {
    pub(super) fn run() {
        eprintln!("SKIP: the desktop measurements run on Windows only");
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

    /// The only account the run takes place under: the standard user of the EC2 builders.
    const DESKTOP_USER: &str = "console-runner";

    /// Stops the daemon of this run's channel when dropped: on every way out of the test.
    struct StopDaemon(Channel);

    impl Drop for StopDaemon {
        fn drop(&mut self) {
            let options = ClientOptions::new(self.0.clone(), ClientKind::Cli);
            match Client::connect(&options) {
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

    /// Puts the pinned ConPTY pair beside the programs, where an optimised build looks for it
    /// (spec §13.2: the developer cache is loaded by debug builds only), as an installation would.
    fn install_pinned_conpty(install_dir: &Path) {
        use console_pty::pin;
        let (Some(files), Some(root)) = (pin::for_host(), pin::dev_cache_root()) else { return };
        let (from, to) = (pin::dir_under(&root, files), pin::dir_under(install_dir, files));
        let Ok(entries) = std::fs::read_dir(&from) else { return };
        if std::fs::create_dir_all(&to).is_err() {
            return;
        }
        for entry in entries.flatten() {
            let _ = std::fs::copy(entry.path(), to.join(entry.file_name()));
        }
    }

    pub(super) fn run() {
        let user = std::env::var("USERNAME").unwrap_or_default();
        assert!(
            user.eq_ignore_ascii_case(DESKTOP_USER),
            "refusing to run as {user:?}: the measurement opens a window, takes the focus and \
             types; it runs only as {DESKTOP_USER} on an EC2 desktop builder"
        );
        let exe = std::env::current_exe().expect("the test's own path");
        let profile_dir = exe
            .parent()
            .and_then(|dir| if dir.ends_with("deps") { dir.parent() } else { Some(dir) })
            .expect("a profile directory")
            .to_path_buf();
        let console = profile_dir.join("console.exe");
        for program in ["console.exe", "consoled.exe", "console-host.exe"] {
            assert!(
                profile_dir.join(program).is_file(),
                "{program} is missing: build it in the same command (`-p console -p consoled -p \
                 console-host`)"
            );
        }
        install_pinned_conpty(&profile_dir);
        let profile = match profile_dir.file_name().and_then(|name| name.to_str()) {
            Some("release") => "bench (optimised)",
            Some("debug") => "test (unoptimised, debug assertions)",
            _ => "unknown",
        };
        let target = profile_dir.parent().expect("the target directory");
        let out = target.join("criterion").join("m1-11");
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("crates")
            .join("console-ui")
            .join("examples")
            .join("m1_scenarios")
            .join("latency.ps1");
        let channel = Channel::new(format!("m111-{}", std::process::id())).expect("a channel");
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let data_dir: PathBuf = scratch.path().join("data");
        let daemon = StopDaemon(channel.clone());
        let status = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-File"])
            .arg(&script)
            .arg("-Exe")
            .arg(&console)
            .args(["-Channel", channel.as_str()])
            .arg("-DataDir")
            .arg(&data_dir)
            .arg("-Out")
            .arg(&out)
            .args(["-Profile", profile])
            .status();
        drop(daemon);
        let status = status.expect("powershell.exe starts");
        let results = std::fs::read_to_string(out.join("latency.json")).unwrap_or_default();
        println!("results ({}):\n{results}", out.display());
        assert!(status.success(), "the measurement failed: {status}");
    }
}
