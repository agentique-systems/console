//! The review follow-ups of WP M0-04 that WP M1-07 fixes, one section each. (Follow-up 1,
//! the Ctrl-C attribute, is tested in `lifecycle::ctrl_c_ignoring_parent` and, through the
//! product API, in the `contract` suite.)

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use console_pty::conpty::{ConptyApi, ConptyError, ConptySession, SpawnConfig};
use console_pty::pin;

use crate::common::{
    Capture, Process, TIMEOUT, Which, api, assert_no_hosts, both_builds, fixture_config,
    host_children, inbox_findings_hold_on, measure, ms, os_build, parse_ver, wait_for_host_count,
};
use crate::pinned::{REQUIRE_PINNED, locate, required_by, resolve};

// ---------------------------------------------------------------------------------------
// Follow-up 2: tests of the pinned build must not pass silently without it
// ---------------------------------------------------------------------------------------

#[test]
fn only_the_value_one_requires_the_pinned_build() {
    let value = |text: &str| OsString::from(text);
    assert!(required_by(Some(&value("1"))));
    for other in ["", "0", "true", "yes", "11", " 1"] {
        assert!(!required_by(Some(&value(other))), "{other:?}");
    }
    assert!(!required_by(None));
}

#[test]
fn a_missing_pinned_pair_is_a_skip_with_a_reason() {
    let empty = tempfile::tempdir().expect("tempdir");
    let located = locate(Some(empty.path().to_path_buf()));
    let reason = located.clone().expect_err("an empty directory holds no pinned pair");
    assert!(reason.contains(pin::VERSION), "{reason}");
    assert!(reason.contains("cargo xtask conpty"), "the reason must say what to do: {reason}");
    assert!(reason.contains(&empty.path().display().to_string()), "{reason}");
    assert_eq!(resolve(located, false), None, "not required: the test is skipped");

    let no_cache = locate(None).expect_err("no developer cache");
    assert!(no_cache.contains("LOCALAPPDATA"), "{no_cache}");
}

#[test]
fn a_missing_pinned_pair_fails_the_test_when_required() {
    let empty = tempfile::tempdir().expect("tempdir");
    let located = locate(Some(empty.path().to_path_buf()));
    let panic = std::panic::catch_unwind(|| resolve(located, true))
        .expect_err("with the switch set, a missing pinned pair must fail the test");
    let message = panic.downcast_ref::<String>().expect("a formatted panic message");
    assert!(message.contains(REQUIRE_PINNED), "{message}");
    assert!(message.contains("cargo xtask conpty"), "{message}");
}

#[test]
fn an_installed_pinned_pair_is_used_either_way() {
    let dir = PathBuf::from(r"C:\some\conpty");
    assert_eq!(resolve(Ok(dir.clone()), false), Some(dir.clone()));
    assert_eq!(resolve(Ok(dir.clone()), true), Some(dir));
}

// ---------------------------------------------------------------------------------------
// Follow-up 3: in-box expectations belong to the Windows build they were measured on
// ---------------------------------------------------------------------------------------

#[test]
fn the_build_number_is_read_from_the_output_of_ver() {
    assert_eq!(parse_ver("\r\nMicrosoft Windows [Version 10.0.19045.6466]\r\n"), Some(19_045));
    // Localized, and without a revision.
    assert_eq!(parse_ver("Microsoft Windows [version 10.0.26100.1742]"), Some(26_100));
    assert_eq!(parse_ver("Microsoft Windows [Version 10.0.22631]"), Some(22_631));
    for garbage in ["", "Microsoft Windows", "[Version ten]", "[Version 10.0]", "[]"] {
        assert_eq!(parse_ver(garbage), None, "{garbage:?}");
    }
}

#[test]
fn this_machine_reports_its_build_number() {
    let build = os_build().expect("`cmd /c ver` reports the Windows build");
    // ConPTY exists since build 17763.
    assert!(build >= 17_763, "{build}");
}

#[test]
fn inbox_findings_hold_only_on_the_builds_they_were_measured_on() {
    for build in [19_041, 19_042, 19_043, 19_044, 19_045] {
        assert!(inbox_findings_hold_on(Some(build)), "{build}");
    }
    // Windows 10 1809, Windows 11 21H2, 23H2, 24H2, and "could not tell".
    for build in [17_763, 22_000, 22_631, 26_100] {
        assert!(!inbox_findings_hold_on(Some(build)), "{build}");
    }
    assert!(!inbox_findings_hold_on(None));
}

// ---------------------------------------------------------------------------------------
// Follow-up 4: batch scripts
// ---------------------------------------------------------------------------------------

/// A scratch directory under the target directory (its path has no spaces on this machine's
/// layout, and the test does not depend on that).
fn script_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("conpty-batch").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    dir
}

/// Windows would run a `.bat` or `.cmd` program through `cmd.exe`, where an argument such as
/// `&echo INJECTED` is a second command. Such programs are refused before anything starts.
#[test]
fn batch_scripts_are_refused_with_a_typed_error() {
    let api = api(Which::Inbox).expect("the in-box build is always available");
    let dir = script_dir("refused");
    let marker = dir.join("ran.txt");
    for name in ["run.bat", "run.cmd", "RUN2.BAT"] {
        let script = dir.join(name);
        std::fs::write(&script, format!("@echo ran> \"{}\"\r\n", marker.display()))
            .expect("write the script");
        // The second spelling names the same file: Win32 drops trailing dots and spaces.
        for program in [script.clone(), PathBuf::from(format!("{}.", script.display()))] {
            let mut cfg = SpawnConfig::new(&program);
            cfg.args = vec![OsString::from("\"&echo INJECTED")];
            let error = ConptySession::spawn(&api, &cfg).expect_err("a batch script");
            assert!(
                matches!(&error, ConptyError::BatchScript(path) if *path == program),
                "{}: {error:?}",
                program.display()
            );
            let message = error.to_string();
            assert!(message.contains("cmd.exe"), "the error must say what to do: {message}");
        }
    }
    assert_no_hosts("a refused batch script must not start anything");
    assert!(!marker.exists(), "no script may have run");
}

/// What the error tells the caller to do works: `cmd.exe /d /c <script>` runs the script.
fn batch_scripts_run_through_an_explicit_cmd(_which: Which, api: &ConptyApi) {
    let dir = script_dir("explicit");
    let script = dir.join("hello.bat");
    std::fs::write(&script, "@echo off\r\necho BATCH-%1-RAN\r\nexit /b 5\r\n")
        .expect("write the script");
    let system_root = std::env::var_os("SystemRoot").expect("SystemRoot");
    let mut cfg = SpawnConfig::new(Path::new(&system_root).join("System32").join("cmd.exe"));
    cfg.args = vec!["/d".into(), "/c".into(), script.into_os_string(), "arg".into()];
    let (session, reader, _input) = ConptySession::spawn(api, &cfg).expect("spawn cmd.exe");
    let cap = Capture::start(reader);
    cap.expect("BATCH-arg-RAN");
    assert_eq!(session.wait(TIMEOUT).expect("wait"), Some(5), "{}", cap.dump());
}
both_builds!(batch_through_cmd, super::batch_scripts_run_through_an_explicit_cmd);

// ---------------------------------------------------------------------------------------
// Follow-up 5: teardown never blocks the caller
// ---------------------------------------------------------------------------------------

/// The worst case for a drop: the child floods, a reader exists but never reads, and with
/// the in-box build `ClosePseudoConsole` cannot return until the output has been drained.
/// The drop still returns at once (it used to take two seconds here), and the reaper thread
/// makes sure that no console host is left.
fn dropping_a_session_returns_at_once(which: Which, api: &ConptyApi) {
    assert_no_hosts("before");
    let (session, reader, input) =
        ConptySession::spawn(api, &fixture_config(&["spam"])).expect("spawn");
    // Nobody reads: the pipe fills and the console host blocks on its next write.
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(host_children().len(), 1);
    let child = Process::open(session.pid()).expect("child is running");

    let started = Instant::now();
    drop(session);
    let dropped = started.elapsed();
    assert!(
        wait_for_host_count(0, TIMEOUT),
        "console host leaked after {:?}: {:?}",
        started.elapsed(),
        host_children()
    );
    let host_gone = started.elapsed();
    measure(
        which,
        "drop-nonblocking",
        &format!("drop took {}; console host gone after {}", ms(dropped), ms(host_gone)),
    );
    assert!(dropped < Duration::from_millis(100), "drop blocked its caller for {dropped:?}");
    assert!(child.wait(TIMEOUT).is_some(), "the child must be gone");
    drop((reader, input));
}
both_builds!(drop_nonblocking, super::dropping_a_session_returns_at_once);

/// A spawn that fails after the pseudoconsole exists (the program is not an executable)
/// returns its error without waiting for the console host to go away, and the host does go.
fn a_failed_spawn_returns_at_once_and_leaves_no_console_host(which: Which, api: &ConptyApi) {
    let dir = script_dir(&format!("not-a-program-{}", which.name()));
    let program = dir.join("text.exe");
    std::fs::write(&program, "this is not an executable").expect("write the file");
    let started = Instant::now();
    let error = ConptySession::spawn(api, &SpawnConfig::new(&program))
        .expect_err("a text file is not a program");
    let failed = started.elapsed();
    assert!(matches!(error, ConptyError::Os { op: "CreateProcessW", .. }), "{error:?}");
    assert!(
        wait_for_host_count(0, TIMEOUT),
        "the console host of the failed spawn is still running: {:?}",
        host_children()
    );
    measure(
        which,
        "failed-spawn",
        &format!(
            "the error came back after {}; host gone after {}",
            ms(failed),
            ms(started.elapsed())
        ),
    );
    assert!(failed < Duration::from_secs(1), "the failed spawn took {failed:?}");
}
both_builds!(failed_spawn, super::a_failed_spawn_returns_at_once_and_leaves_no_console_host);
