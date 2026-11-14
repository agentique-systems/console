//! `spawn_detached` exactly as a Console launcher uses it (spec §6.7): `main` calls
//! `broker_helper_main` first, and later the plain `spawn_detached`, which then uses the
//! launcher's own executable as the Windows broker helper.
//!
//! That needs a `main` of our own, so this test binary does not use the libtest harness
//! (`harness = false`). It implements the small part of the harness command line that
//! `cargo test` and `cargo-nextest` rely on: `--list --format terse` and `--exact <name>`.
//!
//! The one test: a launcher inside a kill-on-close job **without** breakaway calls
//! `spawn_detached`; the job is closed; the daemon is alive and was started through the broker
//! (spec §14.3 Spike C). On Linux and macOS: the daemon outlives the launcher.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use console_platform::spawn::{DetachedCommand, broker_helper_main, spawn_detached};

mod proc;

use proc::{ChildGuard, Lines, PidGuard, field};

const TEST_NAME: &str = "plain_spawn_detached_uses_the_launcher_as_broker_helper";
const LOG_ENV: &str = "CONSOLE_PLATFORM_TEST_LOG";
const STAY_ENV: &str = "CONSOLE_PLATFORM_TEST_STAY";

fn main() {
    // What every Console launcher does first.
    if let Some(code) = broker_helper_main() {
        std::process::exit(code);
    }
    match proc::role().as_deref() {
        Some("launcher") => std::process::exit(launcher()),
        Some("daemon") => std::process::exit(daemon()),
        Some(other) => {
            eprintln!("unknown helper role {other:?}");
            std::process::exit(2);
        }
        None => {}
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|arg| arg == flag);
    if has("--list") {
        // The test is not an ignored one.
        if !has("--ignored") {
            println!("{TEST_NAME}: test");
        }
        return;
    }
    // Any other argument that is not an option is a name filter.
    let mut filters = args.iter().filter(|arg| !arg.starts_with('-')).peekable();
    if filters.peek().is_some() && !filters.any(|filter| TEST_NAME.contains(filter.as_str())) {
        println!("running 0 tests");
        return;
    }

    println!("running 1 test");
    let dir = tempfile::tempdir().expect("temporary directory");
    match run(dir.path()) {
        Ok(()) => println!("test {TEST_NAME} ... ok"),
        Err(error) => {
            println!("test {TEST_NAME} ... FAILED\n{error}");
            // Run the guards' destructors before leaving.
            drop(dir);
            std::process::exit(101);
        }
    }
}

/// The launcher: calls the plain `spawn_detached` and reports the result.
fn launcher() -> i32 {
    // The parent first puts this process into its job object.
    let mut go = String::new();
    std::io::stdin().read_line(&mut go).expect("read go");

    let cmd = DetachedCommand {
        program: std::env::current_exe().expect("current_exe"),
        args: Vec::new(),
        env: vec![(proc::ROLE_ENV.into(), "daemon".into())],
        cwd: None,
        log_file: PathBuf::from(std::env::var_os(LOG_ENV).expect("log path")),
    };
    match spawn_detached(&cmd) {
        Ok(spawned) => {
            println!("{}spawned pid={} method={:?}", proc::MARK, spawned.pid, spawned.method);
        }
        Err(error) => println!("{}error {error}", proc::MARK),
    }
    std::io::stdout().flush().expect("flush");
    if std::env::var_os(STAY_ENV).is_some() {
        // Stay until the parent's job kills us.
        std::thread::sleep(Duration::from_secs(120));
    }
    0
}

/// The detached process: says who it is on standard output (the log file) and lingers.
fn daemon() -> i32 {
    println!("{}daemon pid={}", proc::MARK, std::process::id());
    std::io::stdout().flush().expect("flush");
    std::thread::sleep(proc::DETACHED_LIFETIME);
    0
}

fn run(dir: &Path) -> Result<(), String> {
    let test_start = std::time::SystemTime::now();
    let this_exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let log = dir.join("daemon.log");
    let mut command = proc::self_command("launcher");
    command.env(LOG_ENV, &log).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    if cfg!(windows) {
        command.env(STAY_ENV, "1");
    }
    let mut launcher = ChildGuard(command.spawn().map_err(|e| format!("spawn launcher: {e}"))?);
    let stdout = Lines::spawn(launcher.0.stdout.take().expect("piped stdout"));

    // Kill-on-close, no breakaway: what cargo, IDEs, and some terminals do to their children.
    #[cfg(windows)]
    let job = {
        let job = proc::win::Job::new(false);
        job.assign(&launcher.0);
        job
    };
    let mut stdin = launcher.0.stdin.take().expect("piped stdin");
    stdin.write_all(b"go\n").map_err(|e| format!("write go: {e}"))?;

    let line = stdout
        .next_marked("", Duration::from_secs(60))
        .ok_or_else(|| "the launcher did not report".to_owned())?;
    if !line.starts_with("spawned") {
        return Err(format!("launcher failed: {line}"));
    }
    let pid: u32 = field(&line, "pid").and_then(|pid| pid.parse().ok()).ok_or("no pid")?;
    let method = field(&line, "method").ok_or("no method")?;
    // The ID comes from the launcher's output: pinned and verified before it may be killed.
    let _daemon = PidGuard::pin(pid, &this_exe, test_start)?;
    println!("plain spawn_detached: the launcher reported method {method}");

    #[cfg(windows)]
    {
        if method != "Broker" {
            return Err(format!("expected method Broker, got {method}"));
        }
        // Closing the job kills the launcher, which proves that it was inside.
        drop(job);
        if launcher.wait_timeout(Duration::from_secs(10)).is_none() {
            return Err("closing the job did not kill the launcher".to_owned());
        }
    }
    #[cfg(unix)]
    {
        if !["Setsid", "SystemdRun"].contains(&method) {
            return Err(format!("unexpected method {method}"));
        }
        if launcher.wait_timeout(Duration::from_secs(30)).is_none() {
            return Err("the launcher did not exit".to_owned());
        }
    }

    std::thread::sleep(Duration::from_millis(500));
    if !proc::is_alive(pid) {
        return Err("the daemon did not survive its launcher".to_owned());
    }
    #[cfg(windows)]
    if proc::win::in_any_job(pid) != Some(false) {
        return Err("the daemon is still a member of a job".to_owned());
    }
    let described = proc::wait_for_marked_line(&log, "daemon", Duration::from_secs(30))
        .ok_or_else(|| "the daemon wrote nothing to its log".to_owned())?;
    if field(&described, "pid") != Some(pid.to_string().as_str()) {
        return Err(format!("unexpected daemon description: {described}"));
    }
    Ok(())
}
