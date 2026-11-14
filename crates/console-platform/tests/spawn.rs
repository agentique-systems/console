//! Process tests for `console_platform::spawn` (spec §6.7 detachment; §14.3 Spike C job case;
//! §19 risk "Windows job-object teardown").
//!
//! Three processes take part: the test (the launcher's parent), a **launcher** that calls
//! `spawn_detached_with`, and the **daemon** it starts. All three are this test binary; see
//! `proc/mod.rs`. On Windows the broker adds a fourth, short-lived one: the broker helper.
//!
//! The job tests build their own job objects, so they do not depend on whether the test runner
//! put this process in a job (cargo-nextest does; see `job_probe`).

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use console_platform::spawn::{
    BrokerHelper, DetachedCommand, SpawnError, broker_helper_main, spawn_detached_with,
};

mod proc;

use proc::{ChildGuard, Lines, PidGuard, field};

const LOG_ENV: &str = "CONSOLE_PLATFORM_TEST_LOG";
#[cfg(windows)]
const DIR_ENV: &str = "CONSOLE_PLATFORM_TEST_DIR";
const STAY_ENV: &str = "CONSOLE_PLATFORM_TEST_STAY";
const WAIT_ENV: &str = "CONSOLE_PLATFORM_TEST_WAIT";
/// Which broker helper the launcher uses: unset for the real one, `none`, `broken`, or
/// `copy` for the copy of this binary at [`HELPER_PATH_ENV`].
const HELPER_ENV: &str = "CONSOLE_PLATFORM_TEST_HELPER";
const HELPER_PATH_ENV: &str = "CONSOLE_PLATFORM_TEST_HELPER_PATH";
const INHERIT_ENV: &str = "CONSOLE_PLATFORM_TEST_INHERIT";
const MARK_ENV: &str = "CONSOLE_PLATFORM_TEST_MARK";

/// Arguments that must reach the daemon unchanged. The daemon is a libtest binary, so they
/// must not look like options; with `--exact` they are filters that match no test.
const TRICKY_ARGS: [&str; 6] =
    ["two words", "quo\"te", "back\\slash\\", "tab\tinside", "", "ünï-côdé"];

/// Entry point of the helper processes. A normal test run passes straight through.
#[test]
fn helper_entry() {
    // Windows broker helper: recognised by its token argument, whatever the environment says.
    if let Some(code) = broker_helper_main() {
        std::process::exit(code);
    }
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

fn helper() -> BrokerHelper {
    BrokerHelper { program: this_exe(), args: proc::helper_args() }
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

// --- helper roles ----------------------------------------------------------------------------

/// Calls `spawn_detached_with` and reports the result on standard output.
fn launcher() -> i32 {
    if std::env::var_os(WAIT_ENV).is_some() {
        // The parent first puts this process into its job objects.
        let mut go = String::new();
        std::io::stdin().read_line(&mut go).expect("read go");
    }
    let log = PathBuf::from(std::env::var_os(LOG_ENV).expect("log path"));
    let helper = match std::env::var(HELPER_ENV).as_deref() {
        Ok("none") => None,
        // An executable that never calls `broker_helper_main`: the broker starts it, and it
        // exits without doing anything.
        Ok("broken") => Some(BrokerHelper {
            program: PathBuf::from(std::env::var_os("ComSpec").expect("ComSpec")),
            args: vec!["/d".into(), "/c".into(), "rem".into()],
        }),
        // A helper whose path has spaces and whose arguments have spaces and quotes. The
        // extra argument is a test filter that matches nothing.
        Ok("copy") => {
            let mut args = proc::helper_args();
            args.push(r#"say "hi" twice"#.into());
            Some(BrokerHelper {
                program: PathBuf::from(std::env::var_os(HELPER_PATH_ENV).expect("helper path")),
                args,
            })
        }
        _ => Some(helper()),
    };
    match spawn_detached_with(&daemon_command(&log), helper.as_ref()) {
        Ok(spawned) => println!(
            "{}spawned pid={} method={:?} console={}",
            proc::MARK,
            spawned.pid,
            spawned.method,
            u8::from(has_console())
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

/// Spec §6.7: the daemon outlives its launcher, is not attached to the launcher's console,
/// reads from the null device, and writes standard output and standard error to its log.
/// Brief tests 5 and 7; test 8 (own session) on Linux and macOS.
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
    assert!(line.starts_with("spawned"), "launcher failed: {line}");
    let report = parse_report(&line);
    // The ID comes from the launcher's output: pinned and verified before it may be killed.
    let daemon = PidGuard::pin(report.pid, &this_exe(), test_start).expect("the reported daemon");
    println!("detached: the launcher reported method {}", report.method);

    let status = launcher.wait_timeout(Duration::from_secs(30)).expect("launcher exits");
    assert!(status.success(), "launcher status {status}");

    // Brief test 7: the launcher's pipe ends reach end-of-file while the daemon is alive, so
    // the daemon holds no copy of them.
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
            ["NotInJob", "Breakaway", "Broker"].contains(&report.method.as_str()),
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
        // Brief test 8: the child leads its own session.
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
    let error = spawn_detached_with(&cmd, Some(&helper())).unwrap_err();
    assert!(matches!(error, SpawnError::Start { .. }), "{error:?}");
}

#[test]
fn missing_log_directory_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let cmd = daemon_command(&dir.path().join("no-such-dir").join("daemon.log"));
    let error = spawn_detached_with(&cmd, Some(&helper())).unwrap_err();
    assert!(matches!(error, SpawnError::LogFile { .. }), "{error:?}");
}

#[test]
fn relative_program_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let cmd = DetachedCommand {
        program: "consoled".into(),
        ..daemon_command(&dir.path().join("daemon.log"))
    };
    let error = spawn_detached_with(&cmd, None).unwrap_err();
    assert!(matches!(error, SpawnError::InvalidCommand(_)), "{error:?}");
}

// --- Windows job cases (spec §14.3 Spike C) ----------------------------------------------------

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

/// One Spike C job case.
#[cfg(windows)]
struct JobCase {
    /// Kill-on-close jobs to put the launcher in, outermost first; `true` allows breakaway.
    jobs: &'static [bool],
    /// The broker helper the launcher uses: `""` for the real one, `"none"`, `"broken"`, or
    /// `"copy"`.
    helper: &'static str,
    /// The `SpawnMethod` the launcher must report.
    method: &'static str,
    /// Whether the daemon must survive the closing of the jobs.
    survives: bool,
}

/// Runs a job case: a launcher inside kill-on-close jobs spawns the daemon, the jobs are
/// closed, and the daemon is checked afterwards.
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
    if !case.helper.is_empty() {
        command.env(HELPER_ENV, case.helper);
    }
    if case.helper == "copy" {
        // A path with spaces and parentheses; quotes cannot occur in a Windows path.
        let helper_dir = dir.join("helper dir (1)");
        let helper = helper_dir.join("console helper.exe");
        std::fs::create_dir(&helper_dir).map_err(|e| format!("create helper dir: {e}"))?;
        std::fs::copy(this_exe(), &helper).map_err(|e| format!("copy helper: {e}"))?;
        command.env(HELPER_PATH_ENV, &helper);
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
    if !line.starts_with("spawned") {
        return Err(format!("launcher failed: {line}"));
    }
    let report = parse_report(&line);
    // The ID comes from the launcher's output: pinned and verified before it may be killed.
    let _daemon = PidGuard::pin(report.pid, &this_exe(), test_start)?;
    println!("job case {:?}: the launcher reported method {}", case.jobs, report.method);
    if report.method != case.method {
        return Err(format!("expected method {}, got {}", case.method, report.method));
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

    if case.survives {
        std::thread::sleep(Duration::from_millis(500));
        if !proc::is_alive(report.pid) {
            return Err("the daemon died when the launcher's job was closed".to_owned());
        }
        if proc::win::in_any_job(report.pid) != Some(false) {
            return Err("the daemon is still a member of a job".to_owned());
        }
        // Brief test 7 again, for the methods where the launcher itself creates the daemon:
        // the launcher is dead, so its pipe ends only stay open if the daemon inherited them.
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
    } else if !proc::wait_until(Duration::from_secs(10), || !proc::is_alive(report.pid)) {
        return Err("the daemon was expected to die with the job, but it is alive".to_owned());
    }
    Ok(())
}

#[cfg(windows)]
const CASE_BREAKAWAY_ALLOWED: JobCase =
    JobCase { jobs: &[true], helper: "", method: "Breakaway", survives: true };

/// Brief test 6, first half (Spike C): a launcher in a kill-on-close job **without**
/// breakaway spawns the daemon; the job is closed; the daemon is alive and reports `Broker`.
#[cfg(windows)]
#[test]
fn daemon_survives_kill_on_close_job_without_breakaway_through_the_broker() {
    let dir = tempfile::tempdir().unwrap();
    let case = JobCase { jobs: &[false], helper: "", method: "Broker", survives: true };
    run_job_case(dir.path(), &case).unwrap();
}

/// Brief test 6, second half: a job that allows breakaway yields `Breakaway`.
///
/// Breakaway only leaves *every* job when every job in the chain allows it, so this case must
/// start from a process that is in no job. When the test runner has put this process in a job
/// (cargo-nextest does), the case runs in a driver process that the code under test has
/// detached from that job.
#[cfg(windows)]
#[test]
fn daemon_breaks_away_from_a_job_that_allows_it() {
    let test_start = std::time::SystemTime::now();
    let dir = tempfile::tempdir().unwrap();
    if proc::win::current_job_limits().is_none() {
        run_job_case(dir.path(), &CASE_BREAKAWAY_ALLOWED).unwrap();
        return;
    }

    let log = dir.path().join("scenario.log");
    let cmd = DetachedCommand {
        program: this_exe(),
        args: proc::helper_args(),
        env: vec![(proc::ROLE_ENV.into(), "scenario".into()), (DIR_ENV.into(), dir.path().into())],
        cwd: None,
        log_file: log.clone(),
    };
    let driver = spawn_detached_with(&cmd, Some(&helper())).unwrap();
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
/// Microsoft Learn). The spawn must notice and use the broker instead.
#[cfg(windows)]
#[test]
fn partial_breakaway_from_nested_jobs_falls_back_to_the_broker() {
    let dir = tempfile::tempdir().unwrap();
    let case = JobCase { jobs: &[false, true], helper: "", method: "Broker", survives: true };
    run_job_case(dir.path(), &case).unwrap();
}

/// Without a broker helper the spawn cannot leave a job that forbids breakaway. It must say so
/// (`InsideJob`) instead of pretending: the daemon then dies with the job.
#[cfg(windows)]
#[test]
fn without_a_broker_the_spawn_reports_inside_job() {
    let dir = tempfile::tempdir().unwrap();
    let case = JobCase { jobs: &[false], helper: "none", method: "InsideJob", survives: false };
    run_job_case(dir.path(), &case).unwrap();
}

/// "If no broker works, start inside the job and return `InsideJob`": here the broker starts a
/// helper that does nothing. The launcher must notice, fall back, and say so; exactly one
/// daemon runs.
#[cfg(windows)]
#[test]
fn a_failing_broker_falls_back_to_inside_job() {
    let dir = tempfile::tempdir().unwrap();
    let case = JobCase { jobs: &[false], helper: "broken", method: "InsideJob", survives: false };
    run_job_case(dir.path(), &case).unwrap();
    let log = std::fs::read_to_string(dir.path().join("daemon.log")).unwrap_or_default();
    let daemons = log.lines().filter(|line| line.contains("@@ daemon ")).count();
    assert!(daemons <= 1, "more than one daemon was started:\n{log}");
}

/// The broker's command line survives a helper path with spaces and helper arguments with
/// spaces and quotes, end to end: WMI starts the right executable, and it finds its token.
#[cfg(windows)]
#[test]
fn broker_helper_path_and_arguments_may_contain_spaces_and_quotes() {
    let dir = tempfile::tempdir().unwrap();
    let case = JobCase { jobs: &[false], helper: "copy", method: "Broker", survives: true };
    run_job_case(dir.path(), &case).unwrap();
}

/// A broker helper that WMI's command line cannot carry is rejected before anything starts.
#[test]
fn broker_helper_with_control_characters_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("daemon.log");
    let bad = BrokerHelper { program: this_exe(), args: vec!["line\nbreak".into()] };
    let error = spawn_detached_with(&daemon_command(&log), Some(&bad)).unwrap_err();
    assert!(matches!(error, SpawnError::InvalidCommand(_)), "{error:?}");
    assert!(!log.exists(), "something was started");
}
