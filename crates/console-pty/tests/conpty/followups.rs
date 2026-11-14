//! The review follow-ups of WP M0-04 that WP M1-07 fixes, one section each. (Follow-up 1,
//! the Ctrl-C attribute, is tested in `lifecycle::ctrl_c_ignoring_parent` and, through the
//! product API, in the `contract` suite.)

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use console_pty::conpty::{ConptyApi, ConptyError, ConptySession, SpawnConfig};
use console_pty::pin;

use crate::common::{
    Capture, Process, TIMEOUT, Which, api, assert_no_hosts, both_builds, find, fixture_config,
    host_children, inbox_findings_hold_on, measure, ms, os_build, parse_ver, printable,
    wait_for_host_count,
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
fn batch_scripts_run_through_an_explicit_cmd(which: Which, api: &ConptyApi) {
    // A directory per build: the two variants of this test run at the same time, and each
    // empties its directory first. (They shared one until WP M1-07 round 2, and one of them
    // then failed about once in 40 runs with "path not found".)
    let dir = script_dir(&format!("explicit-{}", which.name()));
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

// ---------------------------------------------------------------------------------------
// Review of WP M1-07, finding 1: nothing in an argument of cmd.exe is a command
// ---------------------------------------------------------------------------------------

fn cmd_exe() -> PathBuf {
    let system_root = std::env::var_os("SystemRoot").expect("SystemRoot");
    Path::new(&system_root).join("System32").join("cmd.exe")
}

/// The cross-platform fixture: its `args` command reports its arguments byte for byte.
fn args_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_pty-fixture"))
}

/// Arguments that are commands, redirections, or variables if `cmd.exe` gets to read them.
/// Had one of the `echo`s run, `INJECTED` would be in the output; had a redirection been
/// honoured, a file would be in the working directory; had a variable been expanded, the
/// argument would not arrive as it was sent.
const HOSTILE: &[&str] = &[
    "a&b",
    "&echo INJECTED",
    "&&echo INJECTED",
    "|echo INJECTED",
    "||echo INJECTED",
    "\"&echo INJECTED&\"",
    "x\" & echo INJECTED & \"y",
    "\"",
    "\"\"",
    "a\"b c\"d",
    "<in.txt",
    ">out.txt",
    ">>out.txt",
    "2>err.txt",
    "(echo INJECTED)",
    "^",
    "^&echo INJECTED",
    "a^b",
    "%OS%",
    "%PATH%",
    "%%OS%%",
    "%",
    "100%",
    "%CD:~0,3%",
    "%CONSOLE_T_SECRET%",
    "!OS!",
    "!CONSOLE_T_SECRET!",
    "!",
    "^!OS^!",
    "",
    " ",
    "a b",
    "tab\there",
    "C:\\dir\\",
    "C:\\dir with space\\",
    "a\\\"b",
    "\\\\",
    "\\",
    "@echo INJECTED",
    ";",
    ",",
    "=",
    "a=b",
    "a,b;c",
    "*.txt",
    "?",
    "~",
    "'",
    "`",
    "$x",
    "caf\u{e9} \u{2713} \u{65e5}\u{672c}",
];

/// Waits for the fixture's report `tag` (lines `TAG:<hex>`, closed by a line `TAG.`) and
/// returns its bytes.
fn report(cap: &Capture, tag: &str) -> Vec<u8> {
    let end = cap.expect(&format!("{tag}.\r\n"));
    let out = cap.snapshot();
    let text = String::from_utf8_lossy(&out[..end]);
    let prefix = format!("{tag}:");
    let mut bytes = Vec::new();
    for line in text.split('\n') {
        // The first line of a report need not start a line of the stream: the console host
        // puts its start-up sequence, and the title that cmd.exe sets, in front of it.
        let line = line.trim_end_matches('\r');
        if let Some(at) = line.rfind(&prefix) {
            let hex = &line[at + prefix.len()..];
            for pair in hex.as_bytes().chunks(2) {
                let digits = std::str::from_utf8(pair).expect("hex digits");
                bytes.push(u8::from_str_radix(digits, 16).expect("hex digits"));
            }
        }
    }
    bytes
}

/// `out` without window-title sequences (`OSC 0 ; text`, ended by ST or BEL).
fn without_titles(out: &[u8]) -> Vec<u8> {
    const TITLE: &[u8] = b"\x1b]0;";
    let mut kept = Vec::new();
    let mut rest = out;
    while let Some(at) = find(rest, TITLE) {
        kept.extend_from_slice(&rest[..at]);
        let title = &rest[at + TITLE.len()..];
        let end =
            title.iter().position(|&byte| byte == 0x07 || byte == 0x1b).unwrap_or(title.len());
        // Skip the terminator as well: BEL, or ESC and the backslash after it.
        let skip = if title.get(end) == Some(&0x1b) { end + 2 } else { end + 1 };
        rest = &title[skip.min(title.len())..];
    }
    kept.extend_from_slice(rest);
    kept
}

/// Runs `cmd.exe <switches> <fixture> args <HOSTILE…>` in an empty working directory and
/// checks that the fixture got exactly the hostile arguments and that nothing else happened.
fn hostile_arguments_arrive_literally(api: &ConptyApi, switches: &[&str], fixture: &Path) {
    let cwd = tempfile::tempdir().expect("tempdir");
    let mut cfg = SpawnConfig::new(cmd_exe());
    cfg.cwd = Some(cwd.path().to_path_buf());
    // The caller's environment, plus a variable whose value would show an expansion.
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    env.push(("CONSOLE_T_SECRET".into(), "EXPANDED".into()));
    cfg.env = Some(env);
    cfg.args = switches.iter().map(OsString::from).collect();
    cfg.args.push(fixture.as_os_str().to_owned());
    cfg.args.push("args".into());
    cfg.args.extend(HOSTILE.iter().map(OsString::from));

    let (session, reader, _input) = ConptySession::spawn(api, &cfg).expect("spawn cmd.exe");
    let cap = Capture::start(reader);
    let received = report(&cap, "ARGS");
    let received: Vec<String> = received
        .split(|&byte| byte == 0)
        .map(|arg| String::from_utf8(arg.to_vec()).expect("UTF-8 argument"))
        .collect();
    // Every argument is followed by a NUL, so the split leaves one empty piece at the end.
    let (last, received) = received.split_last().expect("at least the final piece");
    assert_eq!(last, "", "{switches:?}");
    assert_eq!(received, HOSTILE, "{switches:?}: the arguments must arrive as they were sent");

    if switches.iter().any(|switch| switch.eq_ignore_ascii_case("/k")) {
        // cmd.exe stays, as an interactive shell; let it reach its prompt.
        cap.settle(Duration::from_millis(300), Duration::from_secs(3));
        assert_eq!(session.try_wait().expect("try_wait"), None);
    } else {
        assert_eq!(session.wait(TIMEOUT).expect("wait"), Some(0), "{}", cap.dump());
    }
    // With `/k`, cmd.exe shows the command it runs in the window title. That is the command
    // line as text, not the output of anything that ran, so titles are left out of the search.
    let out = without_titles(&cap.snapshot());
    assert!(find(&out, b"INJECTED").is_none(), "{switches:?}: a command ran: {}", printable(&out));
    assert!(find(&out, b"EXPANDED").is_none(), "{switches:?}: a variable was expanded");
    let left: Vec<_> = std::fs::read_dir(cwd.path())
        .expect("read the working directory")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert!(left.is_empty(), "{switches:?}: a redirection was honoured: {left:?}");
    drop(session);
}

/// The reviewer's reproduction, and every other operator: with `cmd.exe /c`, an argument such
/// as `a&b` used to run `b`, and `%OS%` used to be expanded.
#[test]
fn cmd_runs_nothing_and_expands_nothing_from_its_arguments() {
    let Some(api) = api(Which::Pinned) else { return };
    hostile_arguments_arrive_literally(&api, &["/d", "/c"], &args_fixture());
    hostile_arguments_arrive_literally(&api, &["/D", "/C"], &args_fixture());
}

/// The switches the quoting relies on override what the caller asked for: delayed expansion
/// is off although the caller wrote `/v:on`, and extensions are on although the caller wrote
/// `/e:off` (the `%` escape needs them).
#[test]
fn cmd_quoting_holds_whatever_switches_the_caller_passes() {
    let Some(api) = api(Which::Pinned) else { return };
    hostile_arguments_arrive_literally(&api, &["/d", "/v:on", "/c"], &args_fixture());
    hostile_arguments_arrive_literally(&api, &["/d", "/e:off", "/q", "/c"], &args_fixture());
}

/// `/k` takes a command the same way and then stays as a shell.
#[test]
fn cmd_k_is_quoted_like_cmd_c() {
    let Some(api) = api(Which::Pinned) else { return };
    hostile_arguments_arrive_literally(&api, &["/d", "/k"], &args_fixture());
}

/// The command itself may have a hostile name too: a program in a directory whose name has
/// spaces and operators in it is run, and nothing else.
#[test]
fn cmd_runs_a_program_whose_path_has_operators_in_it() {
    let Some(api) = api(Which::Pinned) else { return };
    let dir = script_dir("odd names").join("a & b (c) %OS% ^d!");
    std::fs::create_dir_all(&dir).expect("create the directory");
    let fixture = dir.join("pty-fixture.exe");
    std::fs::copy(args_fixture(), &fixture).expect("copy the fixture");
    hostile_arguments_arrive_literally(&api, &["/d", "/c"], &fixture);
}

/// A batch script gets hostile arguments without anything in them being run on the way.
#[test]
fn a_batch_script_can_be_given_hostile_arguments() {
    let Some(api) = api(Which::Pinned) else { return };
    let dir = script_dir("hostile-batch");
    let script = dir.join("count args.bat");
    // The script does not look at its parameters: what a script does with them once it has
    // them is its own business. This is about the way there.
    std::fs::write(&script, "@echo off\r\necho SCRIPT-RAN\r\nexit /b 7\r\n")
        .expect("write the script");
    let mut cfg = SpawnConfig::new(cmd_exe());
    cfg.cwd = Some(dir.clone());
    cfg.args = vec!["/d".into(), "/c".into(), script.clone().into_os_string()];
    cfg.args.extend(HOSTILE.iter().map(OsString::from));
    let (session, reader, _input) = ConptySession::spawn(&api, &cfg).expect("spawn cmd.exe");
    let cap = Capture::start(reader);
    cap.expect("SCRIPT-RAN");
    assert_eq!(session.wait(TIMEOUT).expect("wait"), Some(7), "{}", cap.dump());
    let out = cap.snapshot();
    assert!(find(&out, b"INJECTED").is_none(), "a command ran: {}", printable(&out));
    let left: Vec<_> = std::fs::read_dir(&dir)
        .expect("read the directory")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(left, [script.file_name().expect("name")], "a redirection was honoured");
}

/// What cannot be made safe is refused before anything starts, with a typed error.
#[test]
fn cmd_arguments_that_cannot_be_quoted_are_refused() {
    let api = api(Which::Inbox).expect("the in-box build is always available");
    let cases: [&[&str]; 6] = [
        &["/d", "/c", "echo", "line\nbreak"],
        &["/d", "/c", "echo", "carriage\rreturn"],
        &["echo", "hello"],
        &["/d", "&echo INJECTED", "/c", "echo", "x"],
        &["/d/c", "echo", "x"],
        &["/cecho", "x"],
    ];
    for args in cases {
        let mut cfg = SpawnConfig::new(cmd_exe());
        cfg.args = args.iter().map(OsString::from).collect();
        let error = ConptySession::spawn(&api, &cfg).expect_err("must be refused");
        assert!(matches!(error, ConptyError::InvalidArgument(_)), "{args:?}: {error:?}");
        assert!(error.to_string().contains("cmd.exe"), "{args:?}: {error}");
    }
    assert_no_hosts("a refused command line must not start anything");
}

// ---------------------------------------------------------------------------------------
// Review of WP M1-07, finding 2: a dropped session never leaves a reader a stream with holes
// ---------------------------------------------------------------------------------------

/// The session is dropped while a live reader is not reading. After two seconds the reaper
/// discards the output so that the console host can exit. The reader, when it reads again,
/// gets an error and no data: what it would read now comes from behind what was discarded.
fn a_stalled_reader_gets_an_error_after_a_drop_not_a_stream_with_holes(
    _which: Which,
    api: &ConptyApi,
) {
    assert_no_hosts("before");
    let (session, mut reader, input) =
        ConptySession::spawn(api, &fixture_config(&["spam"])).expect("spawn");
    // The reader takes a little, as a daemon thread would, and then stalls.
    let mut first = [0u8; 256];
    reader.read_exact(&mut first).expect("the first bytes");
    std::thread::sleep(Duration::from_millis(500));

    drop(session);
    assert!(wait_for_host_count(0, TIMEOUT), "console host leaked: {:?}", host_children());
    let mut buf = [0u8; 4096];
    for _ in 0..3 {
        let error = reader.read(&mut buf).expect_err("no data from behind the discarded output");
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted, "{error}");
    }
    drop(input);
}
both_builds!(
    drop_stalled_reader,
    super::a_stalled_reader_gets_an_error_after_a_drop_not_a_stream_with_holes
);
