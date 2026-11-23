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
//!     --cargo-profile bench -p console -p console-gui -p consoled -p console-host -p console-integration-tests \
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
    real::run("latency.ps1", "latency.json", false);
}

/// Scenario G in the window: a Git Bash notebook (the store is seeded with one), `(sleep 2; echo
/// done) &`. Run with the same command as the latency test and this name.
#[test]
#[ignore] // STATUS: opens windows and sends input: only on an EC2 desktop builder (see the top of this file)
fn the_git_bash_notebook_on_a_desktop() {
    real::run("git_bash.ps1", "g-results.json", true);
}

#[cfg(not(windows))]
mod real {
    pub(super) fn run(_: &str, _: &str, _: bool) {
        eprintln!("SKIP: the desktop scenarios run on Windows only");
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

    /// Ends the script this test started when dropped.
    struct KillOnDrop(std::process::Child);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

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

    /// Seeds the store the window will open with one Git Bash surface (Prompt level).
    fn seed_git_bash(data_dir: &Path, channel: &Channel) {
        let detection = console_platform::profiles::detect();
        let detected =
            detection.profiles.iter().find(|p| p.id == "host:git-bash").expect("Git Bash");
        let profile =
            consoled::notebook::first_run::profile_of(detected).expect("a Git Bash profile");
        let dirs = console_platform::dirs::Dirs::under_root(data_dir, channel);
        console_integration_tests::notebook::seed_store(
            &consoled::store_root(&dirs.data),
            profile.launch,
        )
        .expect("the seeded store");
    }

    /// Starts the kernel of the seeded surface once the script says the window is up, and says so.
    fn start_kernel_when_window_is_up(out: &Path, channel: &Channel) {
        use console_integration_tests::notebook::{Answer, Request, call, start_kernel};
        let flag = out.join("window.flag");
        let deadline = std::time::Instant::now() + Duration::from_secs(150);
        while !flag.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
        let options = ClientOptions::new(channel.clone(), ClientKind::Cli);
        // The window starts its daemon after it is up.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let client = loop {
            match Client::connect(&options) {
                Ok(client) => break client,
                Err(error) if std::time::Instant::now() < deadline => {
                    let _ = error;
                    std::thread::sleep(Duration::from_millis(300));
                }
                Err(error) => panic!("the window's daemon: {error}"),
            }
        };
        let list = Request::ListSurfaces(console_protocol::client::pb::ListSurfaces {
            after: Vec::new(),
            limit: 0,
        });
        let Ok(Answer::Surfaces(page)) = call(&client, list) else { panic!("surfaces") };
        let surface = console_domain::workspace::Surface::try_from(
            page.surfaces.into_iter().next().expect("the seeded surface"),
        )
        .expect("a surface");
        start_kernel(&client, surface.id).expect("the kernel starts");
        std::fs::write(out.join("kernel.flag"), "up").expect("the flag");
    }

    pub(super) fn run(script_name: &str, results_name: &str, git_bash: bool) {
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
        for program in ["console.exe", "console-gui.exe", "consoled.exe", "console-host.exe"] {
            assert!(
                profile_dir.join(program).is_file(),
                "{program} is missing: build it in the same command (`-p console -p console-gui \
                 -p consoled -p console-host`)"
            );
        }
        install_pinned_conpty(&profile_dir);
        let profile = match profile_dir.file_name().and_then(|name| name.to_str()) {
            Some("release") => "bench-optimised",
            Some("debug") => "test-unoptimised",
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
            .join(script_name);
        let channel = Channel::new(format!("m111-{}", std::process::id())).expect("a channel");
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let data_dir: PathBuf = scratch.path().join("data");
        if git_bash {
            seed_git_bash(&data_dir, &channel);
        }
        let daemon = StopDaemon(channel.clone());
        let _ = std::fs::remove_file(out.join("window.flag"));
        let _ = std::fs::remove_file(out.join("kernel.flag"));
        let child = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-File"])
            .arg(&script)
            .env("M111_EXE", &console)
            .env("M111_CHANNEL", channel.as_str())
            .env("M111_DATA_DIR", &data_dir)
            .env("M111_OUT", &out)
            .env("M111_PROFILE", profile)
            .spawn()
            .expect("powershell.exe starts");
        // A failure below must not leave the script running: it ends with this guard.
        let mut child = KillOnDrop(child);
        if git_bash {
            start_kernel_when_window_is_up(&out, &channel);
        }
        let status = child.0.wait().expect("the script ends");
        drop(daemon);
        let results = std::fs::read_to_string(out.join(results_name)).unwrap_or_default();
        println!("results ({}):\n{results}", out.display());
        assert!(status.success(), "the measurement failed: {status}");
    }
}
