//! Scenarios P and Q on a real Windows desktop with WSL2 (spec §6.10, §13.4, §18): the real
//! `console`, the real `consoled` it starts, a PowerShell 7 kernel and a WSL2 kernel of a real
//! distribution through the real agent, driven through the keyboard and the mouse and read
//! through UI Automation by `tests/wsl_desktop.ps1`, which says what it checks. Screenshots
//! `p-1-profile`, `p-2-show`, `p-3-stopped`, `q-1-drop`, `q-2-link`.
//!
//! # Where it runs
//!
//! Only on an EC2 WSL desktop builder, as its standard user `console-runner`, with the
//! distribution the run imported named in `CONSOLE_WSL_DISTRO` (`docs/infra/remote.md` "WSL
//! builders"): it opens windows, takes the focus, types, clicks, drags from Explorer, captures
//! the window, and stops WSL (`wsl --shutdown`). It is ignored unless asked for, and refuses any
//! other user or a machine without that variable. The agent and the Linux `console` are built
//! first, beside the session host:
//!
//! ```text
//! xtask remote run --os windows --gpui --wsl --desktop --direct-nextest \
//!     --prepare "xtask wsl-agent --target x86_64-unknown-linux-musl" --wp M3-14 -- \
//!     nextest run --config-file apps/console/tests/scenarios.nextest.toml -p console \
//!     -p console-gui -p consoled -p console-host --run-ignored only --no-capture \
//!     the_wsl_scenarios_on_a_desktop
//! ```

/// Ignored unless asked for; see the top of this file.
#[test]
#[ignore] // STATUS: opens windows, sends input, and stops WSL: only on an EC2 WSL desktop builder
fn the_wsl_scenarios_on_a_desktop() {
    real::run("m3-14");
}

#[cfg(not(windows))]
mod real {
    pub(super) fn run(_results: &str) {
        eprintln!("SKIP: Scenarios P and Q are Windows-specific (spec §18)");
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

    /// Runs `tests/wsl_desktop.ps1` and keeps its results under `target/criterion/<results>`.
    pub(super) fn run(results: &str) {
        let user = std::env::var("USERNAME").unwrap_or_default();
        assert!(
            user.eq_ignore_ascii_case(DESKTOP_USER),
            "refusing to run as {user:?}: the scenarios open windows, take the focus, send input \
             and stop WSL; they run only as {DESKTOP_USER} on an EC2 WSL desktop builder"
        );
        let Some(distro) = std::env::var("CONSOLE_WSL_DISTRO").ok().filter(|d| !d.is_empty())
        else {
            panic!("CONSOLE_WSL_DISTRO is not set: this is no WSL builder (remote run --wsl)");
        };
        let console = PathBuf::from(env!("CARGO_BIN_EXE_console"));
        for program in ["console-gui.exe", "consoled.exe", "console-host.exe"] {
            let path = console.with_file_name(program);
            assert!(path.is_file(), "{} is missing: build it in the same command", path.display());
        }
        let agent = console.with_file_name("wsl-agent").join("x86_64");
        assert!(
            agent.join("console-wsl-agent").is_file() && agent.join("console").is_file(),
            "{} lacks the agent or the Linux console: `--prepare \"xtask wsl-agent\"`",
            agent.display()
        );
        let channel = Channel::new(format!("{}-{}", results.replace('-', ""), std::process::id()))
            .expect("a channel");
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let data_dir = scratch.path().join("data");
        let out = results_dir(&console, results);
        std::fs::create_dir_all(out.join("logs")).expect("the results directory");
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("wsl_desktop.ps1");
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
            .args(["-Distro", &distro])
            .status();
        drop(daemon);
        let status = status.expect("powershell.exe starts");
        let results = std::fs::read_to_string(out.join("results.json")).unwrap_or_default();
        println!("results ({}):\n{results}", out.display());
        assert!(status.success(), "Scenarios P and Q failed: {status}");
    }

    /// `target/criterion/<name>`: where `remote run` collects JSON results from.
    fn results_dir(console: &Path, name: &str) -> PathBuf {
        let target = console.parent().and_then(Path::parent).expect("target/<profile>/console.exe");
        target.join("criterion").join(name)
    }
}
