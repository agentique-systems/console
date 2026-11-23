//! Process tests for `console_platform::spawn` (spec §6.8 "Start and discovery"; §19.2 Spike H
//! "verify detachment from kill-on-close jobs"; §20 risk "Daemon killed by launcher job
//! teardown on Windows").
//!
//! Three processes take part: the test (the launcher's parent), a **launcher** that calls
//! `spawn_detached`, and the **daemon** it starts. All three are this test binary; see
//! `proc/mod.rs`.
//!
//! The job tests build their own job objects, so they do not depend on whether the test runner
//! put this process in a job (cargo does: kill-on-close, no breakaway; see `job_probe`). A test
//! that needs a launcher outside every job prints a visible `SKIP:` when a job of this process
//! forbids breakaway: nothing started from here can leave that job, and spec §6.8 forbids
//! starting the daemon inside it.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use console_platform::spawn::{DetachedCommand, SpawnError, spawn_detached};

mod proc;

use proc::{ChildGuard, Lines, PidGuard, field};

const LOG_ENV: &str = "CONSOLE_PLATFORM_TEST_LOG";
#[cfg(windows)]
const DIR_ENV: &str = "CONSOLE_PLATFORM_TEST_DIR";
const STAY_ENV: &str = "CONSOLE_PLATFORM_TEST_STAY";
const WAIT_ENV: &str = "CONSOLE_PLATFORM_TEST_WAIT";
/// Replaces the daemon program the launcher starts.
const PROGRAM_ENV: &str = "CONSOLE_PLATFORM_TEST_PROGRAM";
const INHERIT_ENV: &str = "CONSOLE_PLATFORM_TEST_INHERIT";
const MARK_ENV: &str = "CONSOLE_PLATFORM_TEST_MARK";

/// Arguments that must reach the daemon unchanged. The daemon is a libtest binary, so they
/// must not look like options; with `--exact` they are filters that match no test.
const TRICKY_ARGS: [&str; 6] =
    ["two words", "quo\"te", "back\\slash\\", "tab\tinside", "", "ünï-côdé"];

/// Entry point of the helper processes. A normal test run passes straight through.
#[test]
fn helper_entry() {
    let Some(role) = proc::role() else { return };
    let code = match role.as_str() {
        "launcher" => launcher(),
        "daemon" => daemon(),
        #[cfg(windows)]
        "scenario" => scenario(),
        other => {
            eprintln!("unknown helper role {other:?}");
            2
        }
    };
    std::process::exit(code);
}

fn this_exe() -> PathBuf {
    std::env::current_exe().expect("current_exe")
}

/// A command that starts this binary as the daemon role, logging to `log`.
fn daemon_command(log: &Path) -> DetachedCommand {
    let mut args = proc::helper_args();
    args.extend(TRICKY_ARGS.iter().map(OsString::from));
    DetachedCommand {
        program: this_exe(),
        args,
        env: vec![(proc::ROLE_ENV.into(), "daemon".into()), (MARK_ENV.into(), "from-cmd".into())],
        cwd: None,
        log_file: log.to_owned(),
    }
}

#[cfg(windows)]
fn has_console() -> bool {
    proc::win::has_console()
}

/// On Linux and macOS "has a console" means "has a controlling terminal".
#[cfg(unix)]
fn has_console() -> bool {
    std::fs::File::open("/dev/tty").is_ok()
}

/// Whether this test process is in a job object (Windows). Only then can a launcher started
/// from here be refused.
fn in_a_job() -> bool {
    #[cfg(windows)]
    {
        proc::win::current_job_limits().is_some()
    }
    #[cfg(unix)]
    {
        false
    }
}

// --- helper roles ----------------------------------------------------------------------------

/// Calls `spawn_detached` and reports the result on standard output: `spawned …`, `refused …`
/// for [`SpawnError::BreakawayRefused`], `start-error os=<code> …` for [`SpawnError::Start`],
/// or `error …`.
fn launcher() -> i32 {
    // What `spawn_detached` logs (its fallbacks say so at info) goes to standard error.
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .try_init();
    if std::env::var_os(WAIT_ENV).is_some() {
        // The parent first puts this process into its job objects.
        let mut go = String::new();
        std::io::stdin().read_line(&mut go).expect("read go");
    }
    let log = PathBuf::from(std::env::var_os(LOG_ENV).expect("log path"));
    let mut cmd = daemon_command(&log);
    if let Some(program) = std::env::var_os(PROGRAM_ENV) {
        cmd.program = program.into();
    }
    match spawn_detached(&cmd) {
        Ok(spawned) => println!(
            "{}spawned pid={} method={:?} console={}",
            proc::MARK,
            spawned.pid,
            spawned.method,
            u8::from(has_console())
        ),
        Err(error @ SpawnError::BreakawayRefused { .. }) => {
            println!("{}refused {error}", proc::MARK);
        }
        Err(SpawnError::Start { program, source }) => println!(
            "{}start-error os={} {}: {source}",
            proc::MARK,
            source.raw_os_error().unwrap_or(-1),
            program.display()
        ),
        Err(error) => println!("{}error {error}", proc::MARK),
    }
    std::io::stdout().flush().expect("flush");
    if std::env::var_os(STAY_ENV).is_some() {
        // Stay until the parent's job kills us.
        std::thread::sleep(Duration::from_secs(120));
    }
    0
}

/// The detached process: describes itself on standard output (the log file) and lingers.
fn daemon() -> i32 {
    let pid = std::process::id();
    #[cfg(windows)]
    let (in_job, session, leader) = (
        u8::from(proc::win::in_any_job(pid).expect("own job state")),
        proc::win::session_id(pid),
        0,
    );
    #[cfg(unix)]
    let (in_job, session, leader) = {
        let sid = rustix::process::getsid(None).expect("getsid");
        (0, sid.as_raw_pid(), u8::from(sid == rustix::process::getpid()))
    };
    println!(
        "{}daemon pid={pid} console={} in_job={in_job} session={session} leader={leader} \
         mark={} inherited={}",
        proc::MARK,
        u8::from(has_console()),
        std::env::var(MARK_ENV).unwrap_or_default(),
        std::env::var(INHERIT_ENV).unwrap_or_default(),
    );
    // Skip the program name and the three harness arguments.
    let args: Vec<String> = std::env::args().skip(4).collect();
    println!("{}args {args:?}", proc::MARK);
    eprintln!("{}stderr reaches the log", proc::MARK);
    // Standard input is the null device: end of file at once, never a blocked read.
    let mut input = Vec::new();
    let read = std::io::stdin().read_to_end(&mut input);
    println!("{}stdin eof={}", proc::MARK, u8::from(matches!(read, Ok(0))));
    std::io::stdout().flush().expect("flush");
    std::thread::sleep(proc::DETACHED_LIFETIME);
    0
}

// --- the launcher's parent -------------------------------------------------------------------

/// What a launcher reported.
struct Report {
    pid: u32,
    method: String,
    launcher_has_console: bool,
}

fn parse_report(line: &str) -> Report {
    Report {
        pid: field(line, "pid").and_then(|pid| pid.parse().ok()).expect("pid in report"),
        method: field(line, "method").expect("method in report").to_owned(),
        launcher_has_console: field(line, "console") == Some("1"),
    }
}

/// Spec §6.8: the daemon outlives its launcher, is not attached to the launcher's console,
/// reads from the null device, and writes standard output and standard error to its log; on
/// Linux and macOS it leads its own session.
///
/// When a job of this test process forbids breakaway, the launcher is refused instead
/// (`SpawnError::BreakawayRefused`): then nothing may have run, and the rest is a visible
/// `SKIP:`.
#[test]
fn detached_child_outlives_launcher_and_logs_to_file() {
    let test_start = std::time::SystemTime::now();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("daemon.log");
    let launcher_cwd = dir.path().join("launcher-cwd");
    std::fs::create_dir(&launcher_cwd).unwrap();

    let mut command = proc::self_command("launcher");
    command
        .env(LOG_ENV, &log)
        .env(INHERIT_ENV, "yes")
        .current_dir(&launcher_cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut launcher = ChildGuard(command.spawn().unwrap());
    let stdout = Lines::spawn(launcher.0.stdout.take().unwrap());
    let stderr = Lines::spawn(launcher.0.stderr.take().unwrap());

    let line = stdout.next_marked("", Duration::from_secs(60)).expect("launcher report");
    if line.starts_with("refused") {
        assert!(in_a_job(), "a launcher outside every job was refused: {line}");
        let status = launcher.wait_timeout(Duration::from_secs(30)).expect("launcher exits");
        assert!(status.success(), "launcher status {status}");
        let ran = proc::wait_for_marked_line(&log, "daemon", Duration::from_secs(2));
        assert_eq!(ran, None, "a refused start ran the daemon");
        println!(
            "SKIP: detached_child_outlives_launcher_and_logs_to_file: the launcher reported \
             `{line}`; a job of this test process forbids breakaway, so the detached start can \
             only be shown from a test process outside such a job"
        );
        return;
    }
    assert!(line.starts_with("spawned"), "launcher failed: {line}");
    let report = parse_report(&line);
    // The ID comes from the launcher's output: pinned and verified before it may be killed.
    let daemon = PidGuard::pin(report.pid, &this_exe(), test_start).expect("the reported daemon");
    println!("detached: the launcher reported method {}", report.method);

    let status = launcher.wait_timeout(Duration::from_secs(30)).expect("launcher exits");
    assert!(status.success(), "launcher status {status}");

    // The launcher's pipe ends reach end-of-file while the daemon is alive, so the daemon holds
    // no copy of them.
    assert!(stdout.wait_eof(Duration::from_secs(10)), "daemon holds the launcher's stdout");
    assert!(stderr.wait_eof(Duration::from_secs(10)), "daemon holds the launcher's stderr");
    assert!(proc::is_alive(report.pid), "daemon died with its launcher");

    // Standard output and standard error go to the log file.
    let wait = Duration::from_secs(30);
    let described = proc::wait_for_marked_line(&log, "daemon", wait).expect("daemon log line");
    assert_eq!(field(&described, "pid"), Some(report.pid.to_string().as_str()), "{described}");
    assert!(proc::wait_for_marked_line(&log, "stderr reaches the log", wait).is_some());
    assert_eq!(proc::wait_for_marked_line(&log, "stdin", wait).as_deref(), Some("stdin eof=1"));

    // Arguments and environment arrive unchanged: inherited variables and `env` overrides.
    let expected_args = format!("args {:?}", TRICKY_ARGS);
    assert_eq!(proc::wait_for_marked_line(&log, "args", wait), Some(expected_args));
    assert_eq!(field(&described, "mark"), Some("from-cmd"), "{described}");
    assert_eq!(field(&described, "inherited"), Some("yes"), "{described}");

    // Not attached to the launcher's console (Windows) / controlling terminal (unix).
    assert_eq!(field(&described, "console"), Some("0"), "{described}");
    #[cfg(windows)]
    {
        assert!(report.launcher_has_console, "the launcher must have a console for this test");
        // Detached for real: outside every job, and in the launcher's own logon session
        // (the `Local\` namespace of the instance lock is per session).
        assert!(
            ["NotInJob", "Breakaway"].contains(&report.method.as_str()),
            "unexpected method {}",
            report.method
        );
        assert_eq!(field(&described, "in_job"), Some("0"), "{described}");
        let own_session = proc::win::session_id(std::process::id()).to_string();
        assert_eq!(field(&described, "session"), Some(own_session.as_str()), "{described}");
    }
    #[cfg(unix)]
    {
        let _ = report.launcher_has_console;
        assert!(["Setsid", "SystemdRun"].contains(&report.method.as_str()), "{}", report.method);
        // The child leads its own session.
        assert_eq!(field(&described, "leader"), Some("1"), "{described}");
    }

    // The daemon does not keep the launcher's working directory busy.
    std::fs::remove_dir(&launcher_cwd).expect("launcher's working directory is free");

    std::thread::sleep(Duration::from_millis(300));
    assert!(proc::is_alive(report.pid), "daemon exited early");
    drop(daemon);
    assert!(proc::wait_until(Duration::from_secs(5), || !proc::is_alive(report.pid)));
}

#[test]
fn missing_program_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let cmd = DetachedCommand {
        program: dir.path().join("no-such-program.exe"),
        ..daemon_command(&dir.path().join("daemon.log"))
    };
    let error = spawn_detached(&cmd).unwrap_err();
    assert!(matches!(error, SpawnError::Start { .. }), "{error:?}");
}

#[test]
fn missing_log_directory_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let cmd = daemon_command(&dir.path().join("no-such-dir").join("daemon.log"));
    let error = spawn_detached(&cmd).unwrap_err();
    assert!(matches!(error, SpawnError::LogFile { .. }), "{error:?}");
}

#[test]
fn relative_program_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let cmd = DetachedCommand {
        program: "consoled".into(),
        ..daemon_command(&dir.path().join("daemon.log"))
    };
    let error = spawn_detached(&cmd).unwrap_err();
    assert!(matches!(error, SpawnError::InvalidCommand(_)), "{error:?}");
}

// --- Linux: systemd user units (spec §6.8, §6.9) -----------------------------------------------

/// Whether this user has a systemd user manager (`remote run --user-manager` on a builder).
#[cfg(target_os = "linux")]
fn user_manager() -> bool {
    std::env::var_os("XDG_RUNTIME_DIR")
        .is_some_and(|dir| Path::new(&dir).join("systemd/private").exists())
}

/// Reads `stream` to its end on a thread (lossy UTF-8).
#[cfg(target_os = "linux")]
fn read_all(mut stream: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stream.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

/// The systemd unit of process `pid`: the last path component of its control group.
#[cfg(target_os = "linux")]
fn unit_of(pid: u32) -> String {
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::")).unwrap_or_default();
    path.rsplit('/').next().unwrap_or_default().to_owned()
}

/// Spec §6.8 (Linux: "its own session (`setsid`), started as a transient systemd user unit when
/// systemd is available"): a daemon started from a process in a unit of the user manager (as a
/// GUI runs in the app scope the desktop made for it) lands in a transient scope of its own,
/// and survives that unit being stopped, as the desktop stops an app's scope when it closes it.
/// Needs a user manager (`remote run --user-manager`); elsewhere `SKIP`.
#[cfg(target_os = "linux")]
#[test]
fn the_daemon_gets_a_unit_of_its_own_and_outlives_the_launchers_unit() {
    if !user_manager() {
        println!("SKIP: no systemd user manager for this user (remote run --user-manager)");
        return;
    }
    let test_start = std::time::SystemTime::now();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("daemon.log");
    let nanos = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_nanos());
    let launcher_unit = format!("ck-launcher-{}-{nanos}.service", std::process::id());
    // The launcher runs as a transient unit of the user manager, its standard streams ours.
    let mut command = std::process::Command::new("systemd-run");
    command
        .args(["--user", "--quiet", "--collect", "--pipe", "--wait"])
        .arg(format!("--unit={launcher_unit}"))
        .arg(format!("--setenv={}=launcher", proc::ROLE_ENV))
        .arg(format!("--setenv={LOG_ENV}={}", log.display()))
        .arg(format!("--setenv={STAY_ENV}=1"))
        .arg(format!("--setenv={INHERIT_ENV}=yes"))
        .arg("--")
        .arg(this_exe())
        .args(proc::helper_args())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut launcher = ChildGuard(command.spawn().expect("systemd-run starts"));
    let stdout = Lines::spawn(launcher.0.stdout.take().unwrap());
    let stderr = read_all(launcher.0.stderr.take().unwrap());
    let stop = |unit: &str| {
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "stop", unit])
            .stdin(Stdio::null())
            .output();
    };
    let Some(line) = stdout.next_marked("", Duration::from_secs(60)) else {
        stop(&launcher_unit);
        drop(launcher);
        panic!("no report from the launcher unit; its standard error: {}", stderr.join().unwrap());
    };
    assert!(line.starts_with("spawned"), "launcher failed: {line}");
    let report = parse_report(&line);
    let daemon = PidGuard::pin(report.pid, &this_exe(), test_start).expect("the reported daemon");
    let daemon_unit = unit_of(report.pid);
    println!(
        "launcher unit {launcher_unit}; daemon {} in {daemon_unit}, method {}",
        report.pid, report.method
    );
    assert_eq!(report.method, "SystemdRun", "{line}");
    assert!(
        daemon_unit.starts_with("console-detached-") && daemon_unit.ends_with(".scope"),
        "the daemon's unit: {daemon_unit}"
    );
    // The launcher's unit is stopped: every process in it ends, the daemon does not.
    stop(&launcher_unit);
    let status = launcher.wait_timeout(Duration::from_secs(30)).expect("the launcher unit ends");
    println!("launcher unit stopped: systemd-run ended with {status}");
    std::thread::sleep(Duration::from_millis(500));
    assert!(proc::is_alive(report.pid), "the daemon ended with the launcher's unit");
    assert_eq!(unit_of(report.pid), daemon_unit, "still in its own unit");
    let described = proc::wait_for_marked_line(&log, "daemon", Duration::from_secs(30))
        .expect("daemon log line");
    assert_eq!(field(&described, "leader"), Some("1"), "its own session too: {described}");
    drop(daemon);
    assert!(proc::wait_until(Duration::from_secs(5), || !proc::is_alive(report.pid)));
}

/// A program that ends at once with a failure status inside its scope is started once: its end
/// is not taken for a failure of `systemd-run`, which would start it again in its own session
/// (the start marker tells the two apart). No marker is left behind. Needs a user manager
/// (`remote run --user-manager`); elsewhere `SKIP`.
#[cfg(target_os = "linux")]
#[test]
fn a_program_that_fails_at_once_in_its_scope_is_started_once() {
    use console_platform::spawn::SpawnMethod;
    if !user_manager() {
        println!("SKIP: no systemd user manager for this user (remote run --user-manager)");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let starts = dir.path().join("starts.txt");
    for round in 0..5 {
        let _ = std::fs::remove_file(&starts);
        let spawned = spawn_detached(&DetachedCommand {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "echo started >> \"$1\"; exit 3".into(),
                "sh".into(),
                starts.clone().into_os_string(),
            ],
            env: Vec::new(),
            cwd: None,
            log_file: dir.path().join("program.log"),
        })
        .expect("spawn");
        assert_eq!(spawned.method, SpawnMethod::SystemdRun, "round {round}");
        // Time for a second start, had there been one, to write its line.
        std::thread::sleep(Duration::from_millis(500));
        let text = std::fs::read_to_string(&starts).unwrap_or_default();
        assert_eq!(text.lines().count(), 1, "round {round}: {text:?}");
    }
    let left: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".started"))
        .collect();
    assert!(left.is_empty(), "start markers left: {left:?}");
}

/// Spec §6.8: without a systemd user manager the start falls back to the process's own session
/// (`setsid`), cleanly, and the launcher's log says so.
#[cfg(target_os = "linux")]
#[test]
fn without_a_user_manager_the_daemon_runs_in_its_own_session_and_the_log_says_so() {
    let test_start = std::time::SystemTime::now();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("daemon.log");
    let mut command = proc::self_command("launcher");
    command
        .env(LOG_ENV, &log)
        // No runtime directory, so no user manager to talk to (as without systemd).
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut launcher = ChildGuard(command.spawn().unwrap());
    let stdout = Lines::spawn(launcher.0.stdout.take().unwrap());
    let stderr = read_all(launcher.0.stderr.take().unwrap());
    let line = stdout.next_marked("", Duration::from_secs(60)).expect("launcher report");
    assert!(line.starts_with("spawned"), "launcher failed: {line}");
    let report = parse_report(&line);
    let daemon = PidGuard::pin(report.pid, &this_exe(), test_start).expect("the reported daemon");
    assert_eq!(report.method, "Setsid", "{line}");
    let status = launcher.wait_timeout(Duration::from_secs(30)).expect("launcher exits");
    assert!(status.success(), "launcher status {status}");
    let said = stderr.join().expect("the launcher's standard error");
    assert!(said.contains("no systemd user manager"), "the launcher's log: {said}");
    let described = proc::wait_for_marked_line(&log, "daemon", Duration::from_secs(30))
        .expect("daemon log line");
    assert_eq!(field(&described, "leader"), Some("1"), "{described}");
    assert!(proc::is_alive(report.pid), "the daemon runs");
    drop(daemon);
    assert!(proc::wait_until(Duration::from_secs(5), || !proc::is_alive(report.pid)));
}

// --- Windows job cases (spec §19.2 Spike H) ----------------------------------------------------

/// Reports what the test runner's own job allows. Always passes; run with `--no-capture`.
#[cfg(windows)]
#[test]
fn job_probe() {
    use windows::Win32::System::JobObjects::{
        JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
    };
    match proc::win::current_job_limits() {
        None => println!("job_probe: this test process is in no job"),
        Some(flags) => println!(
            "job_probe: in a job; limit flags {flags:#x}; kill_on_job_close={} breakaway_ok={} \
             silent_breakaway_ok={}; NEXTEST={:?}",
            flags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.0 != 0,
            flags & JOB_OBJECT_LIMIT_BREAKAWAY_OK.0 != 0,
            flags & JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK.0 != 0,
            std::env::var("NEXTEST").ok(),
        ),
    }
}

/// What the launcher of a job case must report.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    /// The daemon was started with this `SpawnMethod` and survives the closing of the jobs.
    Detached(&'static str),
    /// The start was refused with `SpawnError::BreakawayRefused`, and nothing ran.
    Refused,
    /// The launcher starts a directory as its program, and the start fails with
    /// `SpawnError::Start` carrying this OS error.
    StartError(i32),
}

/// One job case.
#[cfg(windows)]
struct JobCase {
    /// Kill-on-close jobs to put the launcher in, outermost first; `true` allows breakaway.
    jobs: &'static [bool],
    /// What the launcher must report.
    expect: Expect,
}

/// Runs a job case: a launcher inside kill-on-close jobs spawns the daemon, the jobs are
/// closed, and the outcome is checked.
#[cfg(windows)]
fn run_job_case(dir: &Path, case: &JobCase) -> Result<(), String> {
    use proc::win::Job;

    let test_start = std::time::SystemTime::now();
    let log = dir.join("daemon.log");
    let mut command = proc::self_command("launcher");
    command
        .env(LOG_ENV, &log)
        .env(STAY_ENV, "1")
        .env(WAIT_ENV, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Expect::StartError(_) = case.expect {
        command.env(PROGRAM_ENV, dir);
    }
    let mut launcher = ChildGuard(command.spawn().map_err(|e| format!("spawn launcher: {e}"))?);
    let stdout = Lines::spawn(launcher.0.stdout.take().unwrap());

    // The launcher waits for "go", so it is in every job before it spawns anything.
    let jobs: Vec<Job> = case
        .jobs
        .iter()
        .map(|&breakaway_ok| {
            let job = Job::new(breakaway_ok);
            job.assign(&launcher.0);
            job
        })
        .collect();
    let mut stdin = launcher.0.stdin.take().unwrap();
    stdin.write_all(b"go\n").map_err(|e| format!("write go: {e}"))?;

    let line = stdout
        .next_marked("", Duration::from_secs(60))
        .ok_or_else(|| "the launcher did not report".to_owned())?;
    println!("job case {:?}: the launcher reported `{line}`", case.jobs);
    let method = match case.expect {
        Expect::Detached(method) if line.starts_with("spawned") => method,
        Expect::Refused if line.starts_with("refused") => {
            // No process of this program but the launcher is in the test's jobs: a process
            // created to try the breakaway was ended before it ran. (The launcher's console
            // host may be in them as well.)
            let launcher_pid = launcher.0.id();
            let daemons = |job: &Job| -> Vec<u32> {
                let others = job.process_ids().into_iter().filter(|&pid| pid != launcher_pid);
                others.filter(|&pid| proc::win::runs(pid, &this_exe())).collect()
            };
            for (depth, job) in jobs.iter().enumerate() {
                if !proc::wait_until(Duration::from_secs(10), || daemons(job).is_empty()) {
                    return Err(format!(
                        "job {depth} still holds processes of this program besides the \
                         launcher after the refusal: {:?}",
                        daemons(job)
                    ));
                }
            }
            if let Some(daemon) = proc::wait_for_marked_line(&log, "daemon", Duration::from_secs(2))
            {
                return Err(format!("a refused start ran the daemon: {daemon}"));
            }
            // Closing the jobs kills the launcher, which proves that it was inside.
            drop(jobs);
            if launcher.wait_timeout(Duration::from_secs(10)).is_none() {
                return Err("closing the jobs did not kill the launcher".to_owned());
            }
            return Ok(());
        }
        Expect::StartError(code) if line.starts_with("start-error") => {
            if field(&line, "os") != Some(code.to_string().as_str()) {
                return Err(format!("expected OS error {code}, got `{line}`"));
            }
            drop(jobs);
            if launcher.wait_timeout(Duration::from_secs(10)).is_none() {
                return Err("closing the jobs did not kill the launcher".to_owned());
            }
            return Ok(());
        }
        expect => return Err(format!("expected {expect:?}, got `{line}`")),
    };
    let report = parse_report(&line);
    // The ID comes from the launcher's output: pinned and verified before it may be killed.
    let _daemon = PidGuard::pin(report.pid, &this_exe(), test_start)?;
    if report.method != method {
        return Err(format!("expected method {method}, got {}", report.method));
    }
    if !proc::is_alive(report.pid) {
        return Err("the daemon is not running after the spawn".to_owned());
    }

    // Close the jobs, innermost first. Kill-on-close must take the launcher down: that
    // proves the launcher really was inside.
    for job in jobs.into_iter().rev() {
        drop(job);
    }
    if launcher.wait_timeout(Duration::from_secs(10)).is_none() {
        return Err("closing the job did not kill the launcher".to_owned());
    }

    std::thread::sleep(Duration::from_millis(500));
    if !proc::is_alive(report.pid) {
        return Err("the daemon died when the launcher's job was closed".to_owned());
    }
    if proc::win::in_any_job(report.pid) != Some(false) {
        return Err("the daemon is still a member of a job".to_owned());
    }
    // The launcher is dead, so its pipe ends only stay open if the daemon inherited them.
    if !stdout.wait_eof(Duration::from_secs(10)) {
        return Err("the daemon holds a copy of the launcher's stdout pipe".to_owned());
    }
    let described = proc::wait_for_marked_line(&log, "daemon", Duration::from_secs(30))
        .ok_or_else(|| "the daemon wrote nothing to its log".to_owned())?;
    if field(&described, "pid") != Some(report.pid.to_string().as_str())
        || field(&described, "console") != Some("0")
        || field(&described, "mark") != Some("from-cmd")
    {
        return Err(format!("unexpected daemon description: {described}"));
    }
    std::thread::sleep(Duration::from_millis(300));
    if !proc::is_alive(report.pid) {
        return Err("the daemon exited early".to_owned());
    }
    Ok(())
}

#[cfg(windows)]
const CASE_BREAKAWAY_ALLOWED: JobCase =
    JobCase { jobs: &[true], expect: Expect::Detached("Breakaway") };

/// Spec §6.8: a launcher in a kill-on-close job **without** breakaway is refused with
/// `SpawnError::BreakawayRefused`; no daemon runs inside the job, and none outside it.
#[cfg(windows)]
#[test]
fn a_launcher_in_a_job_without_breakaway_is_refused_and_nothing_runs() {
    let dir = tempfile::tempdir().unwrap();
    let case = JobCase { jobs: &[false], expect: Expect::Refused };
    run_job_case(dir.path(), &case).unwrap();
}

/// Spec §12.3: a refusal that does not come from a job is reported as it is, never as a job's.
/// A launcher in a kill-on-close job that allows breakaway starts a directory as its program;
/// the OS answers `ERROR_ACCESS_DENIED`, which must arrive as `SpawnError::Start` with that
/// error, not as `SpawnError::BreakawayRefused`.
#[cfg(windows)]
#[test]
fn access_denied_under_a_job_that_allows_breakaway_is_a_start_error() {
    use windows::Win32::Foundation::ERROR_ACCESS_DENIED;

    let dir = tempfile::tempdir().unwrap();
    let denied = ERROR_ACCESS_DENIED.0.cast_signed();
    let case = JobCase { jobs: &[true], expect: Expect::StartError(denied) };
    run_job_case(dir.path(), &case).unwrap();
}

/// A job that allows breakaway yields `Breakaway`, and the daemon survives the closing of
/// the job.
///
/// Breakaway only leaves *every* job when every job in the chain allows it, so this case must
/// start from a process that is in no job. When the test runner has put this process in a job,
/// the case runs in a driver process that the code under test detaches from that job; when a
/// job of this process forbids breakaway (cargo's), that is refused too, and the case is a
/// visible `SKIP:`.
#[cfg(windows)]
#[test]
fn daemon_breaks_away_from_a_job_that_allows_it() {
    let test_start = std::time::SystemTime::now();
    let dir = tempfile::tempdir().unwrap();
    let Some(flags) = proc::win::current_job_limits() else {
        run_job_case(dir.path(), &CASE_BREAKAWAY_ALLOWED).unwrap();
        return;
    };

    let log = dir.path().join("scenario.log");
    let cmd = DetachedCommand {
        program: this_exe(),
        args: proc::helper_args(),
        env: vec![(proc::ROLE_ENV.into(), "scenario".into()), (DIR_ENV.into(), dir.path().into())],
        cwd: None,
        log_file: log.clone(),
    };
    let driver = match spawn_detached(&cmd) {
        Ok(driver) => driver,
        Err(error @ SpawnError::BreakawayRefused { .. }) => {
            println!(
                "SKIP: daemon_breaks_away_from_a_job_that_allows_it: a job around this test \
                 process forbids breakaway (the immediate job has limit flags {flags:#x}; an \
                 outer one, such as cargo's, can forbid it), so no launcher started from here \
                 can be outside every job ({error})"
            );
            return;
        }
        Err(error) => panic!("cannot start the driver: {error:?}"),
    };
    let _driver = PidGuard::pin(driver.pid, &this_exe(), test_start).expect("the driver");
    println!("breakaway case: the driver left the test runner's job by {:?}", driver.method);
    let result = proc::wait_for_marked_line(&log, "scenario", Duration::from_secs(90));
    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(
        result.as_deref(),
        Some("scenario ok"),
        "driver ({:?}) log:\n{log_text}",
        driver.method
    );
}

/// The driver of `daemon_breaks_away_from_a_job_that_allows_it`, outside every job.
#[cfg(windows)]
fn scenario() -> i32 {
    let dir = PathBuf::from(std::env::var_os(DIR_ENV).expect("scenario dir"));
    let result = if proc::win::current_job_limits().is_some() {
        Err("the scenario driver is itself in a job".to_owned())
    } else {
        run_job_case(&dir, &CASE_BREAKAWAY_ALLOWED)
    };
    match result {
        Ok(()) => println!("{}scenario ok", proc::MARK),
        Err(error) => println!("{}scenario failed: {}", proc::MARK, error.replace('\n', " ")),
    }
    std::io::stdout().flush().expect("flush");
    0
}

/// Nested jobs: the inner job allows breakaway, the outer one does not. `CreateProcess` with
/// `CREATE_BREAKAWAY_FROM_JOB` succeeds but leaves the child in the outer job ("Nested Jobs",
/// Microsoft Learn). The spawn must notice before the child runs, end it, and refuse.
#[cfg(windows)]
#[test]
fn partial_breakaway_from_nested_jobs_is_refused_and_nothing_runs() {
    let dir = tempfile::tempdir().unwrap();
    let case = JobCase { jobs: &[false, true], expect: Expect::Refused };
    run_job_case(dir.path(), &case).unwrap();
}
