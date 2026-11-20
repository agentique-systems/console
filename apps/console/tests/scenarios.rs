//! The acceptance scenarios of the notebook window on a real Windows desktop (spec §18 A, C, D,
//! E, F): the real `console.exe`, the real `consoled.exe` it starts, a PowerShell 7 kernel in a
//! real session host, Python and Neovim, driven through the keyboard and the mouse and read
//! through UI Automation by `tests/scenarios.ps1`.
//!
//! # Where it runs
//!
//! Only on an EC2 desktop builder, as its standard user `console-runner`: it opens windows,
//! takes the focus, types, clicks, and captures the window (`docs/progress/wp/COMMON.md`, "The
//! machine is in use by a person"). It is ignored unless asked for, and it refuses any other
//! user:
//!
//! ```text
//! xtask remote run --os windows --desktop --wp M1-08 -- nextest run \
//!     --config-file apps/console/tests/scenarios.nextest.toml -p console -p consoled \
//!     -p console-host --run-ignored only --no-capture the_notebook_window
//! ```
//!
//! (`-p consoled -p console-host` builds the daemon and the session host next to `console.exe`,
//! where the window starts them from; the config file lets the run take minutes.) Scenario G
//! needs a bash kernel (M1-10) and is not run.
//!
//! The run uses a channel and a data directory of its own (a fresh install for Scenario A). The
//! test starts the daemon itself, as a child it holds: the test runner keeps tests in a job
//! object that forbids breakaway, so a daemon the window started would refuse to start
//! (`SpawnError::BreakawayRefused`, spec §6.8). The window then finds that daemon as it finds
//! one a launcher started. At the end the daemon is stopped through the channel, and ended
//! through its handle if it does not stop.

/// Ignored unless asked for; see the top of this file.
#[test]
#[ignore] // STATUS: opens windows and sends input: only on an EC2 desktop builder (see the top of this file)
fn the_notebook_window_on_a_desktop() {
    real::run();
}

#[cfg(not(windows))]
mod real {
    pub(super) fn run() {
        eprintln!("SKIP: the desktop scenarios run on Windows (UI Automation) only");
    }
}

#[cfg(windows)]
mod real {
    use std::fs::File;
    use std::os::windows::process::CommandExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use console_client::{Client, ClientOptions};
    use console_protocol::Channel;
    use console_protocol::common::handshake::ClientKind;

    /// The only account the run takes place under: the standard user of the EC2 desktop
    /// builders.
    const DESKTOP_USER: &str = "console-runner";

    /// `CREATE_NO_WINDOW`: the daemon runs without a console window of its own.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// How long the daemon may take to serve.
    const DAEMON_START: Duration = Duration::from_secs(60);

    /// The daemon this run started; stopped through its channel, else ended through its
    /// handle, on every way out of the test.
    struct Daemon {
        child: Child,
        channel: Channel,
    }

    impl Drop for Daemon {
        fn drop(&mut self) {
            stop_daemon(&self.channel);
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = self.child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            // Our own child only.
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn start_daemon(daemon: &Path, channel: &Channel, data_dir: &Path, log: &Path) -> Daemon {
        let output = File::create(log).expect("the daemon's output file");
        let errors = output.try_clone().expect("the daemon's output file");
        let child = Command::new(daemon)
            .args(["--channel", channel.as_str(), "--data-dir"])
            .arg(data_dir)
            .stdin(Stdio::null())
            .stdout(output)
            .stderr(errors)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("consoled.exe starts");
        let daemon = Daemon { child, channel: channel.clone() };
        let options = ClientOptions::new(channel.clone(), ClientKind::Cli);
        let deadline = Instant::now() + DAEMON_START;
        loop {
            match Client::connect(&options) {
                Ok(_) => return daemon,
                Err(error) => {
                    assert!(Instant::now() < deadline, "the daemon does not serve: {error}");
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }

    pub(super) fn run() {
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
        let channel = Channel::new(format!("m108-{}", std::process::id())).expect("a channel");
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let data_dir = scratch.path().join("data");
        let repo = scratch.path().join("repo");
        let out = results_dir(&console);
        std::fs::create_dir_all(out.join("logs")).expect("the results directory");
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("scenarios.ps1");
        let daemon = start_daemon(
            &console.with_file_name("consoled.exe"),
            &channel,
            &data_dir,
            &out.join("logs").join("consoled.stdio.txt"),
        );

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
            .status();
        // Whatever happened, the daemon this run started is stopped.
        drop(daemon);
        let status = status.expect("powershell.exe starts");
        let results = std::fs::read_to_string(out.join("results.json")).unwrap_or_default();
        println!("results ({}):\n{results}", out.display());
        assert!(status.success(), "the scenarios failed: {status}");
    }

    /// `target/criterion/m1-08`: where `remote run` collects JSON results from.
    fn results_dir(console: &Path) -> PathBuf {
        let target = console.parent().and_then(Path::parent).expect("target/<profile>/console.exe");
        target.join("criterion").join("m1-08")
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
