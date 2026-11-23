//! The one real end-to-end run of the GUI against the daemon (spec §3.1, §3.10, §6.1, §6.8,
//! §7.2, §8.5).
//!
//! Real `consoled.exe`, the real window `console-gui.exe` (the program `console.exe` starts,
//! ADR-117; started here directly, as a child this test holds), read from outside through UI
//! Automation:
//!
//! 1. a daemon is running; the window connects and shows its version;
//! 2. the daemon is asked to stop (a `stop_daemon` request); the window shows that it lost the
//!    connection, starts a new daemon by itself (another daemon instance), and shows that one;
//! 3. the window is closed; the daemon it started is still alive;
//! 4. that daemon is asked to stop, and nothing of this run is left.
//!
//! # The machine is in use by a person
//!
//! The run is **off unless asked for** (`docs/progress/wp/COMMON.md`):
//!
//! ```text
//! $env:CONSOLE_E2E = '1'
//! pwsh scripts/cargo-slot.ps1 nextest run -p console-ui -p console -p console-gui -p consoled -E 'binary(e2e)' --no-capture
//! ```
//!
//! (`-p console-gui -p consoled` in the same command builds the window and the daemon next to
//! `console` from this checkout.)
//!
//! * It runs only when a **second display** exists; the window opens there
//!   (`console --avoid-primary-display`, which opens no window at all otherwise), **without
//!   the keyboard focus** (`--no-activate`), and the probe reports if it ever becomes the
//!   foreground window, which fails the run.
//! * The probe is a script, started as `powershell.exe -NoProfile -NonInteractive -File`
//!   under whatever execution policy the machine has. If PowerShell refuses to run it, the
//!   test prints `SKIP` with the reason and stops; it never tries another policy or another
//!   way of starting it.
//! * No program is started in a console window of its own (`CREATE_NO_WINDOW`).
//! * Nothing is captured, and no input is sent. The probe reads names of elements of this
//!   run's own window and, at the end, posts `WM_CLOSE` to it.
//! * **Every process is stopped through something this test owns.** The first daemon, the
//!   window and the probe are children whose handles the test keeps. The second daemon is
//!   started by the window, detached, so the test has no handle to it: it is stopped by a
//!   `stop_daemon` request over this run's own channel, never by process ID or name. A guard
//!   does all of that on every way out of the test, a failed assertion included.
//! * The channel name is unique to the run. Before the test returns it looks for processes
//!   whose command line names that channel (read-only) and fails if one is left.
//!
//! Without the variable the test prints `SKIP` and passes.

/// Off unless `CONSOLE_E2E=1`; see the top of this file.
#[test]
fn the_window_follows_its_daemon_through_a_restart() {
    if std::env::var("CONSOLE_E2E").as_deref() != Ok("1") {
        eprintln!("SKIP: the real-window run needs CONSOLE_E2E=1 (see the top of tests/e2e.rs)");
        return;
    }
    real::run();
}

/// UI Automation is the Windows accessibility API; the probe is a PowerShell script. On other
/// platforms there is nothing to run yet (AT-SPI and NSAccessibility probes are pending CI).
#[cfg(not(windows))]
mod real {
    pub(super) fn run() {
        eprintln!("SKIP: the UI Automation probe exists only on Windows");
    }
}

#[cfg(windows)]
mod real {
    use std::ffi::OsStr;
    use std::io::{BufRead as _, BufReader};
    use std::os::windows::process::CommandExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use console_client::{Autostart, Client, ClientError, ClientOptions};
    use console_protocol::Channel;
    use console_protocol::common::handshake::ClientKind;

    /// `CREATE_NO_WINDOW`: no console window of any program of this run may appear.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// The longest any single step may take. Generous: the machine may be busy building.
    const STEP: Duration = Duration::from_secs(20);
    /// How long the probe may live in all. When this runs out it exits (code 3) and leaves
    /// the window alone; the test then fails its wait, and its guard stops the window's
    /// process through the handle it holds.
    const PROBE_SECONDS: u32 = 50;
    /// Marks a line of the probe's standard error in the stream of its lines.
    const STDERR: &str = "STDERR\t";

    fn powershell() -> PathBuf {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        Path::new(&root).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe")
    }

    /// A command that shows no window and shares no standard stream with the test.
    fn hidden(program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    fn unix_ms() -> u64 {
        let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
    }

    /// Runs a short PowerShell command, hidden, and returns what it printed.
    fn powershell_output(script: &str) -> String {
        let output = hidden(powershell())
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .stdout(Stdio::piped())
            .output()
            .expect("Windows PowerShell starts");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// How many displays the desktop has. Read-only.
    fn display_count() -> Option<u32> {
        powershell_output(
            "Add-Type -AssemblyName System.Windows.Forms; \
             [System.Windows.Forms.Screen]::AllScreens.Count",
        )
        .parse()
        .ok()
    }

    /// Processes other than the asking one whose command line names `channel`, as
    /// `name pid` lines. Read-only: nothing is ever done to a process found this way.
    fn processes_naming(channel: &Channel) -> Vec<String> {
        let script = format!(
            "Get-CimInstance Win32_Process | Where-Object {{ $_.ProcessId -ne $PID -and \
             $_.CommandLine -like '*{channel}*' }} | ForEach-Object {{ $_.Name + ' ' + \
             $_.ProcessId }}"
        );
        powershell_output(&script).lines().map(str::to_owned).filter(|l| !l.is_empty()).collect()
    }

    fn client_options(channel: &Channel) -> ClientOptions {
        let mut options = ClientOptions::new(channel.clone(), ClientKind::Cli);
        options.autostart = Autostart::Never;
        options.connect_timeout = Duration::from_secs(5);
        options
    }

    /// Connects to the daemon of `channel` as soon as one answers.
    fn connect_within(channel: &Channel, within: Duration) -> Option<Client> {
        let deadline = Instant::now() + within;
        loop {
            if let Ok(client) = Client::connect(&client_options(channel)) {
                return Some(client);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Asks whatever daemon serves `channel` to stop, by request, until nothing has served
    /// the channel for a moment. Returns whether the channel is free.
    fn stop_daemons_by_request(channel: &Channel, within: Duration) -> bool {
        const QUIET: Duration = Duration::from_millis(600);
        let deadline = Instant::now() + within;
        let mut quiet_since: Option<Instant> = None;
        loop {
            match Client::connect(&client_options(channel)) {
                Err(ClientError::NotRunning) => {
                    let since = *quiet_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= QUIET {
                        return true;
                    }
                }
                Ok(client) => {
                    quiet_since = None;
                    // Forced: ending whatever it runs is the point here.
                    let _ = client.stop_daemon(true);
                }
                Err(_) => quiet_since = None,
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Waits for a child this test started. Returns its exit code, or `None` on a timeout.
    fn wait_for_exit(child: &mut Child, within: Duration) -> Option<i32> {
        let deadline = Instant::now() + within;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Some(status.code().unwrap_or(-1)),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => return None,
            }
        }
    }

    /// Everything this run started. Dropping it leaves nothing behind, on every way out.
    struct Run {
        channel: Channel,
        console: Option<Child>,
        daemon: Option<Child>,
        probe: Option<Child>,
        /// Removed last, after every process that writes into it is gone.
        _data_dir: tempfile::TempDir,
    }

    impl Run {
        /// Stops what is still running. Only children are stopped through their handles; a
        /// daemon the window started is asked to stop over this run's channel.
        fn clean_up(&mut self) -> bool {
            // The window first: while it lives, it would start a daemon again.
            for child in [self.console.take(), self.probe.take()].into_iter().flatten() {
                stop_child(child);
            }
            let free = stop_daemons_by_request(&self.channel, STEP);
            if let Some(daemon) = self.daemon.take() {
                stop_child(daemon);
            }
            free
        }
    }

    impl Drop for Run {
        fn drop(&mut self) {
            if !self.clean_up() {
                eprintln!("WARNING: a daemon still serves channel {}", self.channel);
            }
        }
    }

    /// Ends a child this test started, through the handle from its start, and reaps it.
    fn stop_child(mut child: Child) {
        if matches!(child.try_wait(), Ok(None)) {
            let _ = child.kill();
        }
        let _ = child.wait();
    }

    /// One line of the probe.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Line {
        Window {
            foreground: bool,
            primary_display: bool,
            bounds: String,
        },
        Status {
            at_ms: u64,
            text: String,
        },
        Foreground,
        Closed,
        Error(String),
        /// A line this test does not know.
        Other,
    }

    fn parse(line: &str) -> Line {
        let fields: Vec<&str> = line.split('\t').collect();
        let at = |index: usize| fields.get(index).and_then(|ms| ms.parse().ok()).unwrap_or(0);
        let text = |index: usize| fields.get(index).copied().unwrap_or_default().to_owned();
        match fields[0] {
            "WINDOW" => Line::Window {
                bounds: text(2),
                foreground: text(3) != "foreground=False",
                primary_display: text(4) != "primary_display=False",
            },
            "STATUS" => Line::Status { at_ms: at(1), text: text(2) },
            "FOREGROUND" => Line::Foreground,
            "CLOSED" => Line::Closed,
            "ERROR" => Line::Error(text(1)),
            _ => Line::Other,
        }
    }

    /// Whether PowerShell's error text says that it will not run the script because of the
    /// machine's execution policy. That policy is the owner's: the test then skips.
    fn refused_by_policy(errors: &str) -> bool {
        let errors = errors.to_lowercase();
        [
            "running scripts is disabled",
            "is not digitally signed",
            "execution policy",
            "execution_policies",
            "unauthorizedaccess",
        ]
        .iter()
        .any(|sign| errors.contains(sign))
    }

    /// The probe's output, line by line, with everything it said so far.
    struct Probe {
        lines: mpsc::Receiver<String>,
        transcript: Vec<String>,
        /// A line that was read ahead by [`Probe::started`].
        pending: Option<String>,
    }

    impl Probe {
        /// Waits for the probe's first line. `Err` with PowerShell's words when it refused to
        /// run the script; any other silence fails the test.
        fn started(&mut self) -> Result<(), String> {
            let deadline = Instant::now() + STEP;
            let mut errors = String::new();
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match self.lines.recv_timeout(left) {
                    Ok(raw) => {
                        let Some(error) = raw.strip_prefix(STDERR) else {
                            self.pending = Some(raw);
                            return Ok(());
                        };
                        errors.push_str(error.trim());
                        errors.push(' ');
                        if refused_by_policy(&errors) {
                            return Err(errors.trim().to_owned());
                        }
                    }
                    Err(_) if refused_by_policy(&errors) => return Err(errors.trim().to_owned()),
                    Err(_) => panic!("the probe printed nothing; its errors: {errors}"),
                }
            }
        }

        /// Reads lines until `pick` accepts one. Fails the test if the window ever takes the
        /// focus, if the probe reports an error, or if nothing is accepted in time.
        fn wait<T>(&mut self, what: &str, mut pick: impl FnMut(&Line) -> Option<T>) -> T {
            let deadline = Instant::now() + STEP;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let raw = match self.pending.take() {
                    Some(raw) => raw,
                    None => match self.lines.recv_timeout(left) {
                        Ok(raw) => raw,
                        Err(_) => {
                            panic!("no {what} within {STEP:?}; the probe said:\n{}", self.said())
                        }
                    },
                };
                self.transcript.push(raw.clone());
                let line = parse(&raw);
                match &line {
                    Line::Foreground => panic!("the window became the foreground window"),
                    Line::Error(error) => panic!("the probe failed: {error}\n{}", self.said()),
                    _ => {}
                }
                if let Some(found) = pick(&line) {
                    return found;
                }
            }
        }

        fn said(&self) -> String {
            self.transcript.join("\n")
        }
    }

    // --- the helpers above, without a window -------------------------------------------------

    #[test]
    fn a_policy_refusal_is_recognised_and_other_errors_are_not() {
        // What Windows PowerShell 5.1 prints when the execution policy forbids scripts.
        let refusal = "File C:\\x\\uia_probe.ps1 cannot be loaded because running scripts is \
                       disabled on this system. For more information, see \
                       about_Execution_Policies at https:/go.microsoft.com/fwlink/?LinkID=135170. \
                       + CategoryInfo : SecurityError: (:) [], ParentContainsErrorRecordException \
                       + FullyQualifiedErrorId : UnauthorizedAccess";
        assert!(refused_by_policy(refusal));
        assert!(refused_by_policy("File x.ps1 cannot be loaded. x.ps1 is not digitally signed."));
        // A script that ran and failed is a failure of the test, not a reason to skip.
        assert!(!refused_by_policy("Unable to find type [System.Windows.Automation.Foo]."));
        assert!(!refused_by_policy(""));
    }

    #[test]
    fn probe_lines_are_parsed() {
        assert_eq!(
            parse("WINDOW\tConsole\t-1518,151,1116,739\tforeground=False\tprimary_display=False"),
            Line::Window {
                foreground: false,
                primary_display: false,
                bounds: "-1518,151,1116,739".to_owned()
            }
        );
        // Anything but a clear "False" counts as a violation.
        assert_eq!(
            parse("WINDOW\tConsole\t0,0,1,1\tforeground=True\t"),
            Line::Window { foreground: true, primary_display: true, bounds: "0,0,1,1".to_owned() }
        );
        assert_eq!(
            parse("STATUS\t1700000000123\tDaemon: connecting"),
            Line::Status { at_ms: 1_700_000_000_123, text: "Daemon: connecting".to_owned() }
        );
        // A line this test does not know.
        assert_eq!(parse("TOY\t5\tToy resource: none"), Line::Other);
        assert_eq!(parse("FOREGROUND\t5"), Line::Foreground);
        assert_eq!(parse("CLOSED\t5"), Line::Closed);
        assert_eq!(parse("ERROR\tno window"), Line::Error("no window".to_owned()));
        assert_eq!(parse(&format!("{STDERR}some warning")), Line::Other);
        assert_eq!(parse(""), Line::Other);
    }

    pub(super) fn run() {
        let started = Instant::now();
        let cli_exe = PathBuf::from(env!("CARGO_BIN_EXE_console"));
        let console_exe = cli_exe.with_file_name("console-gui.exe");
        let daemon_exe = cli_exe.with_file_name("consoled.exe");
        for program in [&console_exe, &daemon_exe] {
            if !program.is_file() {
                eprintln!(
                    "SKIP: {} is missing; add `-p console-gui -p consoled` to the command",
                    program.display()
                );
                return;
            }
        }
        let probe_script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/console-ui/tests/uia_probe.ps1");
        assert!(probe_script.is_file(), "{} is missing", probe_script.display());
        match display_count() {
            Some(displays) if displays >= 2 => {}
            other => {
                eprintln!("SKIP: no second display ({other:?}); the window would cover the user's");
                return;
            }
        }

        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().subsec_nanos();
        let channel = Channel::new(format!("t-e2e-{}-{}", std::process::id(), nanos % 100_000))
            .expect("a valid channel name");
        let data_dir = tempfile::Builder::new().prefix("console-e2e-").tempdir().expect("temp dir");
        let data_path = data_dir.path().to_path_buf();
        let close_marker = data_path.join("close-the-window");
        let mut run = Run {
            channel: channel.clone(),
            console: None,
            daemon: None,
            probe: None,
            _data_dir: data_dir,
        };
        assert!(processes_naming(&channel).is_empty(), "the channel name is not unique");

        // --- 1. a running daemon, and the window connects to it ------------------------------
        let daemon = hidden(&daemon_exe)
            .args(["--channel", channel.as_str(), "--data-dir"])
            .arg(&data_path)
            .spawn()
            .expect("consoled starts");
        run.daemon = Some(daemon);
        let control = connect_within(&channel, STEP).expect("the first daemon answers");
        let first_instance = control.daemon().instance;

        let console = hidden(&console_exe)
            .args(["--channel", channel.as_str(), "--no-activate", "--avoid-primary-display"])
            .arg("--data-dir")
            .arg(&data_path)
            .spawn()
            .expect("console-gui starts");
        let console_pid = console.id();
        let console_started = unix_ms();
        run.console = Some(console);

        let mut probe_process = hidden(powershell())
            .args(["-NoProfile", "-NonInteractive", "-File"])
            .arg(&probe_script)
            .args(["-Attach", &console_pid.to_string(), "-CloseMarker"])
            .arg(&close_marker)
            .args(["-TimeoutSeconds", &PROBE_SECONDS.to_string()])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the probe starts");
        let output = probe_process.stdout.take().expect("the probe's output is piped");
        let errors = probe_process.stderr.take().expect("the probe's errors are piped");
        run.probe = Some(probe_process);
        let (sender, lines) = mpsc::channel();
        let error_sender = sender.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        std::thread::spawn(move || {
            for line in BufReader::new(errors).lines().map_while(Result::ok) {
                if error_sender.send(format!("{STDERR}{line}")).is_err() {
                    break;
                }
            }
        });
        let mut probe = Probe { lines, transcript: Vec::new(), pending: None };
        if let Err(refusal) = probe.started() {
            // The policy is the machine owner's. No other policy and no other form is tried;
            // the guard stops the window and the daemon.
            eprintln!("SKIP: PowerShell did not run the probe script: {refusal}");
            return;
        }

        // The window is there, did not take the focus, and is not on the primary display.
        let (foreground, primary_display, bounds) = probe.wait("window", |line| match line {
            Line::Window { foreground, primary_display, bounds } => {
                Some((*foreground, *primary_display, bounds.clone()))
            }
            _ => None,
        });
        assert!(!foreground, "the window is the foreground window");
        assert!(!primary_display, "the window is on the primary display ({bounds})");

        // Read from outside, as a screen reader would: connected, with the daemon's version.
        let (connected_at, status) = probe.wait("connected status", |line| match line {
            Line::Status { at_ms, text } if text.starts_with("Daemon: connected (version ") => {
                Some((*at_ms, text.clone()))
            }
            _ => None,
        });
        assert!(status.contains(env!("CARGO_PKG_VERSION")), "{status}");
        assert_eq!(control.daemon_status().expect("the daemon answers").clients, 2);

        // --- 2. the daemon is stopped by request; the window recovers by itself ---------------
        let stop_sent = unix_ms();
        control.stop_daemon(true).expect("the daemon accepts the stop request");
        drop(control);
        let first_daemon = run.daemon.as_mut().expect("the first daemon is ours");
        let exit = wait_for_exit(first_daemon, STEP);
        assert_eq!(exit, Some(0), "the daemon exits as intended after a stop request");
        let daemon_exited = unix_ms();

        let (lost_at, lost) = probe.wait("reconnecting status", |line| match line {
            Line::Status { at_ms, text }
                if text.starts_with("Daemon: disconnected, reconnecting") =>
            {
                Some((*at_ms, text.clone()))
            }
            _ => None,
        });
        let (back_at, _back) =
            probe.wait("connected status after the restart", |line| match line {
                Line::Status { at_ms, text } if text.starts_with("Daemon: connected (version ") => {
                    Some((*at_ms, text.clone()))
                }
                _ => None,
            });
        // The daemon the window started is another daemon process (spec §7.2), and the window
        // is its client.
        let control = connect_within(&channel, STEP).expect("the second daemon answers");
        assert_ne!(control.daemon().instance, first_instance, "a new daemon process serves");
        assert_eq!(control.daemon_status().expect("the daemon answers").clients, 2);

        // --- 3. the window closes; the daemon carries on (spec §3.10) ------------------------
        std::fs::write(&close_marker, b"close").expect("the marker can be written");
        probe.wait("closed window", |line| (*line == Line::Closed).then_some(()));
        let console = run.console.as_mut().expect("the window is ours");
        let console_exit = wait_for_exit(console, STEP);
        assert_eq!(console_exit, Some(0), "closing the window ends the GUI process cleanly");

        std::thread::sleep(Duration::from_millis(1300));
        let status = control.daemon_status().expect("the daemon is alive after the window closed");
        assert_eq!(status.instance_id, control.daemon().instance.to_bytes());
        assert_eq!(status.clients, 1, "only this test is connected once the window is gone");

        // --- 4. stop the daemon by request; nothing of this run is left -----------------------
        drop(control);
        assert!(run.clean_up(), "the daemon stops when it is asked to");
        let mut left = processes_naming(&channel);
        let deadline = Instant::now() + STEP;
        while !left.is_empty() && Instant::now() < deadline {
            // A daemon that was just starting may not have been listening yet: ask again.
            stop_daemons_by_request(&channel, Duration::from_secs(2));
            left = processes_naming(&channel);
        }
        assert!(left.is_empty(), "processes of this run are left: {left:?}");

        println!("E2E channel={channel} window_bounds={bounds}");
        println!(
            "E2E indicative, busy machine, dev profile: console start -> Connected read through \
             UIA {} ms; stop request -> daemon exited {} ms; stop request -> '{}' {} ms; stop \
             request -> Connected again {} ms; whole run {:?}",
            connected_at.saturating_sub(console_started),
            daemon_exited.saturating_sub(stop_sent),
            lost,
            lost_at.saturating_sub(stop_sent),
            back_at.saturating_sub(stop_sent),
            started.elapsed()
        );
    }
}
