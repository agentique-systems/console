//! POSIX behaviour of `console_platform::procenv::LoginEnv` (spec §6.7: macOS "captured once
//! from a login shell", Linux "inherited from the session/systemd user environment; optionally
//! captured from a login shell").
//!
//! The development machine is Windows, so these tests are compile-checked there and run in CI.
//! Each capture test uses a stand-in shell: a script in a temporary directory, named `sh` so the
//! capture hands it the script the way it would hand it to the user's shell.
#![cfg(unix)]

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use console_platform::procenv::{EnvError, LoginEnv, LoginEnvOptions, NameCase};

/// Writes an executable stand-in shell and returns its path.
fn stand_in_shell(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("sh");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write the stand-in shell");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

fn capturing(shell: PathBuf, timeout: Duration) -> LoginEnv {
    capturing_with_retry(shell, timeout, Duration::ZERO)
}

fn capturing_with_retry(shell: PathBuf, timeout: Duration, retry_after: Duration) -> LoginEnv {
    LoginEnv::new(LoginEnvOptions {
        shell: Some(shell),
        timeout,
        capture_login_shell: true,
        retry_after,
    })
}

/// Waits until `path` has content (the stand-in shell writes it right after starting).
fn read_when_written(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match std::fs::read_to_string(path) {
            Ok(text) if text.ends_with('\n') => return text,
            _ if Instant::now() > deadline => panic!("{} was never written", path.display()),
            _ => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn process_exists(pid: &str) -> bool {
    let pid = rustix::process::Pid::from_raw(pid.trim().parse().expect("a pid")).expect("non-zero");
    rustix::process::test_kill_process(pid).is_ok()
}

/// Whether this user has a systemd user manager to ask (its private socket exists).
#[cfg(target_os = "linux")]
fn user_manager() -> bool {
    std::env::var_os("XDG_RUNTIME_DIR")
        .is_some_and(|dir| Path::new(&dir).join("systemd/private").exists())
}

/// `systemctl --user <args>`, which must succeed.
#[cfg(target_os = "linux")]
fn systemctl_user(args: &[&str]) {
    let out = std::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .expect("systemctl runs");
    assert!(
        out.status.success(),
        "systemctl --user {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The Linux default (spec §6.7) is the session's environment, the one the daemon itself runs
/// in, updated with the systemd user manager's: without a manager exactly this process's
/// environment, and no shell is started either way.
#[cfg(target_os = "linux")]
#[test]
fn the_default_is_the_session_and_user_manager_environment() {
    let options = LoginEnvOptions::default();
    assert!(!options.capture_login_shell);
    // A shell that would fail the test if it were ever started.
    let login = LoginEnv::new(LoginEnvOptions {
        shell: Some(PathBuf::from("/nonexistent/shell/for/procenv")),
        ..options
    });
    let block = login.current().expect("no shell is needed");
    assert_eq!(block.case(), NameCase::Sensitive);
    let process = console_platform::procenv::EnvBlock::from_process();
    if !user_manager() {
        println!("no systemd user manager here: the session's environment alone");
        assert_eq!(block, process);
        return;
    }
    // Every variable of the session is there; the manager may have given some a newer value.
    for (name, _) in process.iter() {
        assert!(block.get(&name.to_string_lossy()).is_some(), "{name:?}");
    }
    assert!(block.len() >= process.len());
}

/// Spec §6.7 (Linux "the session/systemd user environment"), M3-05: a variable set in the user
/// manager after this process started reaches the next login environment, byte for byte, and
/// one removed from it is gone again for a later call. Needs a user manager (`remote run
/// --user-manager`); elsewhere `SKIP`.
#[cfg(target_os = "linux")]
#[test]
fn a_variable_set_in_the_user_manager_reaches_the_next_login_environment() {
    if !user_manager() {
        println!("SKIP: no systemd user manager for this user (remote run --user-manager)");
        return;
    }
    let name = format!(
        "CK_PROCENV_{}_{}",
        std::process::id(),
        std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_nanos())
    );
    let value = "two words, a 'quote', a \"double\", a $dollar, tab\there";
    assert!(std::env::var_os(&name).is_none());
    let login = LoginEnv::new(LoginEnvOptions::default());
    assert_eq!(login.current().expect("environment").get(&name), None);
    systemctl_user(&["set-environment", &format!("{name}={value}")]);
    let block = login.current().expect("environment");
    systemctl_user(&["unset-environment", &name]);
    assert_eq!(block.get(&name), Some(OsStr::new(value)), "the same LoginEnv reads it again");
    assert_eq!(login.current().expect("environment").get(&name), None, "and again after unset");
}

#[test]
fn a_login_shell_capture_keeps_exact_bytes_and_ignores_profile_noise() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Receives `-l -c <script>` like a real shell: records its arguments, prints what a noisy
    // profile would, then runs the script with a known environment.
    let args = dir.path().join("args");
    let shell = stand_in_shell(
        dir.path(),
        &format!(
            "printf '%s\\n' \"$1\" \"$2\" > '{args}'\n\
             echo 'Welcome back! FAKE=noise'\n\
             CONSOLE_T_ML='line one\nline two' CONSOLE_T_EQ='a=b=c' \
             CONSOLE_T_BIN=\"$(printf 'caf\\351')\" /bin/sh -c \"$3\"\n\
             echo 'logout'",
            args = args.display()
        ),
    );
    let login = capturing(shell, Duration::from_secs(30));
    let block = login.current().expect("capture");

    assert_eq!(
        std::fs::read_to_string(&args).expect("args"),
        "-l\n-c\n",
        "a login shell runs the script"
    );
    assert_eq!(block.case(), NameCase::Sensitive);
    assert_eq!(block.get("CONSOLE_T_ML"), Some(OsStr::new("line one\nline two")));
    assert_eq!(block.get("CONSOLE_T_EQ"), Some(OsStr::new("a=b=c")));
    assert_eq!(block.get("CONSOLE_T_BIN").map(OsStr::as_bytes), Some(b"caf\xe9".as_slice()));
    assert_eq!(block.get("FAKE"), None, "text outside the markers is not environment");
    // The shell starts from the environment spec §6.7 orders below it: on Linux the session's
    // updated with the systemd user manager's (the default without a capture), on macOS this
    // process's.
    let base = if cfg!(target_os = "linux") {
        LoginEnv::new(LoginEnvOptions::default()).current().expect("the base environment")
    } else {
        console_platform::procenv::EnvBlock::from_process()
    };
    assert_eq!(block.get("PATH"), base.get("PATH"), "inherited variables stay");
    for artifact in ["_", "SHLVL", "PWD", "OLDPWD"] {
        assert_eq!(block.get(artifact), None, "{artifact} describes the capturing shell");
    }
}

#[test]
fn the_capture_happens_once_per_login_env() {
    let dir = tempfile::tempdir().expect("tempdir");
    let runs = dir.path().join("runs");
    let shell = stand_in_shell(
        dir.path(),
        &format!("echo run >> '{}'\nCONSOLE_T_ONCE=1 exec /bin/sh -c \"$3\"", runs.display()),
    );
    let login = capturing(shell.clone(), Duration::from_secs(30));
    let first = login.current().expect("capture");
    let second = login.current().expect("cached");
    assert_eq!(first, second);
    assert_eq!(first.get("CONSOLE_T_ONCE"), Some(OsStr::new("1")));
    assert_eq!(std::fs::read_to_string(&runs).expect("runs"), "run\n", "one capture, two calls");

    // Another `LoginEnv` (the next daemon start) captures again.
    capturing(shell, Duration::from_secs(30)).current().expect("capture");
    assert_eq!(std::fs::read_to_string(&runs).expect("runs"), "run\nrun\n");
}

#[test]
fn the_timeout_is_enforced_and_the_shell_and_its_children_are_killed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pids = dir.path().join("pids");
    // The shell starts a child and then both hang, as a profile waiting for input would.
    let shell = stand_in_shell(
        dir.path(),
        &format!("sleep 600 &\nprintf '%s %s\\n' \"$$\" \"$!\" > '{}'\nwait", pids.display()),
    );
    let timeout = Duration::from_millis(500);
    let login = capturing(shell.clone(), timeout);

    let started = Instant::now();
    let error = login.current().expect_err("the shell never prints its environment");
    let elapsed = started.elapsed();
    assert!(
        matches!(&error, EnvError::Timeout { shell: reported, timeout: limit }
            if *reported == shell && *limit == timeout),
        "{error}"
    );
    assert!(elapsed >= timeout, "returned after {elapsed:?}");
    assert!(elapsed < Duration::from_secs(20), "returned after {elapsed:?}");

    let recorded = read_when_written(&pids);
    let (shell_pid, child_pid) = recorded.trim().split_once(' ').expect("two pids");
    assert!(!process_exists(shell_pid), "the shell was killed and reaped");
    // The child is reparented and reaped by init shortly after SIGKILL.
    let deadline = Instant::now() + Duration::from_secs(10);
    while process_exists(child_pid) {
        assert!(Instant::now() < deadline, "the shell's child {child_pid} survived");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Spawns that wait behind a profile that hangs must not each wait for a timeout of their own:
/// one capture runs, and its failure answers everyone until the retry time has passed.
#[test]
fn a_hanging_profile_costs_waiting_spawns_one_timeout_in_total() {
    let dir = tempfile::tempdir().expect("tempdir");
    let runs = dir.path().join("runs");
    let shell = stand_in_shell(dir.path(), &format!("echo run >> '{}'\nsleep 600", runs.display()));
    let timeout = Duration::from_millis(500);
    let login = capturing_with_retry(shell, timeout, Duration::from_secs(3600));

    let started = Instant::now();
    let errors: Vec<EnvError> = std::thread::scope(|scope| {
        let callers: Vec<_> =
            (0..6).map(|_| scope.spawn(|| login.current().expect_err("hangs"))).collect();
        callers.into_iter().map(|caller| caller.join().expect("no panic")).collect()
    });
    let elapsed = started.elapsed();

    assert_eq!(std::fs::read_to_string(&runs).expect("runs"), "run\n", "one shell for six calls");
    assert_eq!(errors.iter().filter(|e| matches!(e, EnvError::Timeout { .. })).count(), 1);
    assert_eq!(errors.iter().filter(|e| matches!(e, EnvError::CaptureBackoff { .. })).count(), 5);
    assert!(elapsed < timeout * 4, "six serialised timeouts would take 3 s; took {elapsed:?}");

    // Later calls are answered at once as well, and say when the next attempt is due.
    let started = Instant::now();
    let error = login.current().expect_err("still inside the retry time");
    assert!(started.elapsed() < timeout, "no shell was started");
    assert!(
        matches!(&error, EnvError::CaptureBackoff { retry_in, .. } if *retry_in > Duration::from_secs(3000)),
        "{error}"
    );
    assert_eq!(std::fs::read_to_string(&runs).expect("runs"), "run\n");
}

#[test]
fn a_failed_capture_is_tried_again_after_the_retry_time() {
    let dir = tempfile::tempdir().expect("tempdir");
    let flag = dir.path().join("second-try");
    // Fails (no markers) on the first run, works from the second.
    let shell = stand_in_shell(
        dir.path(),
        &format!(
            "if [ -e '{flag}' ]; then CONSOLE_T_RETRY=ok exec /bin/sh -c \"$3\"; fi\n\
             : > '{flag}'\necho 'profile failed'",
            flag = flag.display()
        ),
    );
    let login = capturing(shell, Duration::from_secs(30));
    let error = login.current().expect_err("no markers");
    assert!(matches!(error, EnvError::MissingMarker(_)), "{error}");
    let block = login.current().expect("the next call tries again");
    assert_eq!(block.get("CONSOLE_T_RETRY"), Some(OsStr::new("ok")));
}

#[test]
fn a_missing_shell_is_an_error_not_a_hang() {
    let login = capturing(PathBuf::from("/nonexistent/dir/for/procenv/sh"), Duration::from_secs(5));
    let error = login.current().expect_err("spawn fails");
    assert!(matches!(error, EnvError::ShellSpawn { .. }), "{error}");
}

/// A shell that cannot run the capture script is not asked to: `/bin/sh -l` runs it instead.
#[test]
fn a_shell_with_foreign_syntax_is_replaced_by_sh() {
    let dir = tempfile::tempdir().expect("tempdir");
    let marker = dir.path().join("started");
    let foreign = dir.path().join("tcsh");
    std::fs::write(&foreign, format!("#!/bin/sh\n: > '{}'\nexit 1\n", marker.display()))
        .expect("write");
    std::fs::set_permissions(&foreign, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    let block = capturing(foreign, Duration::from_secs(60)).current().expect("capture through sh");
    assert!(!marker.exists(), "the foreign shell must not be started");
    assert!(block.get("PATH").is_some());
}
