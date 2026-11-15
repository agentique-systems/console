//! The one end-to-end run of the window's terminal against a real daemon (WP M1-26; spec §4.1,
//! §4.5, §6.3, §6.5): a real `consoled` on a channel of its own, a real `cmd.exe` session, the
//! real connection worker, transport and session view, on GPUI's **headless** test platform.
//!
//! 1. The daemon is started by this test (a child it holds), with a data directory of its own.
//! 2. The window (a test window: nothing on screen) connects, creates the session, shows it.
//! 3. `echo` is typed into the view; the output block shows the echoed text.
//! 4. The window is closed: the session is still running (closing detaches, spec §4.5).
//! 5. The daemon is asked to stop, by request over this run's channel. Every process of the
//!    run (the daemon and what it started, by process ID **and creation time**) is gone.
//!
//! **Off unless asked for**:
//!
//! ```text
//! $env:CONSOLE_TERMINAL_E2E = '1'
//! pwsh scripts/cargo-slot.ps1 nextest run -p console-ui -p consoled -E 'binary(terminal_e2e)' --no-capture
//! ```
//!
//! (`-p consoled` builds the daemon next to the test binaries.) Without the variable, or
//! without the daemon's executable, the test prints `SKIP` and passes. Nothing here acts on a
//! process it did not start: the daemon is stopped by request, or through the handle of the
//! child this test started; the processes the daemon started are only looked at (read-only,
//! each one younger than the daemon, while the daemon's handle is held).

use gpui::TestAppContext;

#[gpui::test]
fn a_real_cmd_session_echoes_what_is_typed(cx: &mut TestAppContext) {
    if std::env::var("CONSOLE_TERMINAL_E2E").as_deref() != Ok("1") {
        eprintln!("SKIP: the real-daemon run needs CONSOLE_TERMINAL_E2E=1 (top of this file)");
        return;
    }
    real::run(cx);
}

#[cfg(not(windows))]
mod real {
    pub(super) fn run(_: &mut gpui::TestAppContext) {
        eprintln!("SKIP: the cmd.exe session exists only on Windows");
    }
}

#[cfg(windows)]
mod real {
    use std::os::windows::process::CommandExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use console_client::{Autostart, Client, ClientError, ClientOptions};
    use console_domain::{ExecEnv, LaunchSpec};
    use console_protocol::{Channel, pb};
    use console_ui::daemon::{ClientConnector, DaemonStart};
    use console_ui::{AppOptions, RootView, open_main_window};
    use gpui::{TestAppContext, VisualTestContext, WindowHandle};

    /// `CREATE_NO_WINDOW`: no console window of any program of this run may appear.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// The longest any single step may take. Generous: the machine may be busy building.
    const STEP: Duration = Duration::from_secs(30);
    /// What is echoed.
    const MARKER: &str = "console-m1-26-e2e";

    fn system32(program: &str) -> PathBuf {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        Path::new(&root).join("System32").join(program)
    }

    /// Runs a short read-only PowerShell query, hidden, under the machine's own policy.
    fn query(script: &str) -> String {
        let output = Command::new(system32("WindowsPowerShell\\v1.0\\powershell.exe"))
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env_remove("PSExecutionPolicyPreference")
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .expect("Windows PowerShell starts");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// `(pid, creation time)` of the processes whose parent is `parent`, each no older than
    /// `born` (a younger process with a reused parent ID is not a child). Read-only.
    fn children(parent: u32, born: u64) -> Vec<(u32, u64)> {
        let script = format!(
            "Get-CimInstance Win32_Process -Filter 'ParentProcessId={parent}' | ForEach-Object \
             {{ \"$($_.ProcessId) $($_.CreationDate.ToFileTimeUtc())\" }}"
        );
        query(&script)
            .lines()
            .filter_map(|line| {
                let (pid, created) = line.split_once(' ')?;
                Some((pid.trim().parse().ok()?, created.trim().parse().ok()?))
            })
            .filter(|(_, created)| *created >= born)
            .collect()
    }

    /// The creation time of process `pid`, if it exists. Read-only.
    fn created(pid: u32) -> Option<u64> {
        let script = format!(
            "Get-CimInstance Win32_Process -Filter 'ProcessId={pid}' | ForEach-Object \
             {{ $_.CreationDate.ToFileTimeUtc() }}"
        );
        query(&script).parse().ok()
    }

    fn options(channel: &Channel) -> ClientOptions {
        let mut options = ClientOptions::new(channel.clone(), pb::ClientKind::Cli);
        options.autostart = Autostart::Never;
        options.connect_timeout = Duration::from_secs(5);
        options
    }

    fn connect_within(channel: &Channel, within: Duration) -> Option<Client> {
        let deadline = Instant::now() + within;
        loop {
            if let Ok(client) = Client::connect(&options(channel)) {
                return Some(client);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Everything this run started; dropping it leaves nothing behind.
    struct Run {
        channel: Channel,
        daemon: Option<Child>,
        data_dir: PathBuf,
    }

    impl Run {
        /// Asks the daemon to stop, by request over this run's channel, and waits for the
        /// child. Returns how long the exit took, or `None` when it had to be ended through
        /// its handle.
        fn stop(&mut self) -> Option<Duration> {
            let Some(mut daemon) = self.daemon.take() else { return Some(Duration::ZERO) };
            let asked = Instant::now();
            if let Ok(client) = Client::connect(&options(&self.channel)) {
                let _ = client.daemon_stop(true);
            }
            while asked.elapsed() < STEP {
                if matches!(daemon.try_wait(), Ok(Some(_))) {
                    return Some(asked.elapsed());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            eprintln!("NOTE: the daemon did not stop within {STEP:?}; ended through its handle");
            let _ = daemon.kill();
            let _ = daemon.wait();
            None
        }
    }

    impl Drop for Run {
        fn drop(&mut self) {
            let _ = self.stop();
            let _ = std::fs::remove_dir_all(&self.data_dir);
        }
    }

    /// Lets the window's tasks run until `done` says so, waiting for the real daemon.
    fn wait_until(
        cx: &mut VisualTestContext,
        what: &str,
        mut done: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        let deadline = Instant::now() + STEP;
        loop {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            assert!(Instant::now() < deadline, "no {what} within {STEP:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The text of every row the view's model holds.
    fn rows(window: WindowHandle<RootView>, cx: &VisualTestContext) -> Vec<String> {
        let Some(view) = window.read_with(cx, |root, _| root.session_view().cloned()).unwrap()
        else {
            return Vec::new();
        };
        view.read_with(cx, |view, _| {
            let document = view.document();
            let mut texts = Vec::new();
            for index in 0..document.block_count() {
                let block = document.block_at(index).expect("a block").clone();
                for row in 0..block.row_count {
                    if let Some(data) = document.row(block.id, row) {
                        texts.push(data.text.clone());
                    }
                }
            }
            texts
        })
    }

    pub(super) fn run(cx: &mut TestAppContext) {
        let started = Instant::now();
        let deps = std::env::current_exe().expect("the test binary has a path");
        let daemon_exe = deps
            .parent()
            .and_then(Path::parent)
            .map(|dir| dir.join("consoled.exe"))
            .filter(|path| path.is_file());
        let Some(daemon_exe) = daemon_exe else {
            eprintln!("SKIP: consoled.exe is not built next to the tests; add `-p consoled`");
            return;
        };
        cx.executor().allow_parking();

        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().subsec_nanos();
        let channel = Channel::new(format!("t-te2e-{}-{}", std::process::id(), nanos % 100_000))
            .expect("a valid channel name");
        let data_dir = std::env::temp_dir().join(format!("console-{channel}"));
        std::fs::create_dir_all(&data_dir).expect("a data directory");
        assert!(
            matches!(Client::connect(&options(&channel)), Err(ClientError::NotRunning)),
            "the channel name is not unique"
        );

        // --- 1. the daemon ------------------------------------------------------------------
        let daemon = Command::new(&daemon_exe)
            .args(["--channel", channel.as_str(), "--data-dir"])
            .arg(&data_dir)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("consoled starts");
        let daemon_pid = daemon.id();
        let mut run = Run { channel: channel.clone(), daemon: Some(daemon), data_dir };
        let daemon_born = created(daemon_pid).expect("the daemon's creation time");
        let control = connect_within(&channel, STEP).expect("the daemon answers");
        assert_eq!(control.daemon().pid, daemon_pid);

        // --- 2. the window ------------------------------------------------------------------
        let cmd = LaunchSpec {
            env: ExecEnv::Host,
            program: system32("cmd.exe").to_string_lossy().into_owned(),
            args: Vec::new(),
            cwd: None,
            env_overrides: Vec::new(),
        };
        let connector =
            ClientConnector::new(channel.clone(), DaemonStart::Never).with_shell(Some(cmd));
        let app_options =
            AppOptions { channel: channel.clone(), activate: false, ..Default::default() };
        let window = cx
            .update(|cx| open_main_window(cx, &app_options, Some(Box::new(connector))))
            .expect("the test platform opens a window");
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, _| window.activate_window());
        let opened = Instant::now();
        wait_until(&mut cx, "prompt", |cx| !rows(window, cx).is_empty());
        let prompt_after = opened.elapsed();

        // --- 3. echo --------------------------------------------------------------------------
        cx.simulate_input(&format!("echo {MARKER}"));
        cx.simulate_keystrokes("enter");
        let typed = Instant::now();
        wait_until(&mut cx, "echoed output", |cx| {
            rows(window, cx).iter().any(|row| row.trim_end() == MARKER)
        });
        let echo_after = typed.elapsed();
        let status = window.read_with(&cx, |root, _| root.shown().clone()).unwrap();
        println!("E2E status line: {:?} / {:?}", status.session, status.status);

        // What the daemon started for the session, while its handle is held: read-only.
        let mut started_by_daemon = children(daemon_pid, daemon_born);
        let grandchildren: Vec<(u32, u64)> =
            started_by_daemon.iter().flat_map(|(pid, born)| children(*pid, *born)).collect();
        started_by_daemon.extend(grandchildren);
        assert!(!started_by_daemon.is_empty(), "the session's processes are the daemon's");

        // --- 4. the window closes; the session carries on (spec §4.5) ----------------------
        cx.update(|window, _| window.remove_window());
        cx.run_until_parked();
        let sessions = control.session_list().expect("the daemon lists its sessions");
        assert_eq!(sessions.len(), 1, "{sessions:?}");
        assert_eq!(
            sessions[0].state.known(),
            Some(pb::SessionState::Running),
            "closing the window ended nothing"
        );
        drop(control);

        // --- 5. stop by request; nothing of this run is left -----------------------------------
        let stop = run.stop();
        let deadline = Instant::now() + STEP;
        let left = loop {
            let left = started_by_daemon
                .iter()
                .copied()
                .chain([(daemon_pid, daemon_born)])
                .filter(|(pid, born)| created(*pid) == Some(*born))
                .collect::<Vec<_>>();
            if left.is_empty() || Instant::now() >= deadline {
                break left;
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        assert!(left.is_empty(), "processes of this run are left (pid, creation): {left:?}");
        println!(
            "E2E indicative, busy machine, dev profile: channel={channel} daemon={daemon_pid} \
             processes={started_by_daemon:?}; window -> prompt {prompt_after:?}; enter -> echo \
             {echo_after:?}; stop request -> exit {stop:?}; whole run {:?}",
            started.elapsed()
        );
    }
}
