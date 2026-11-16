//! The ten contract tests of WP M1-07. Every `console-pty` implementation must pass them;
//! nothing in this file depends on the platform except two documented expectations
//! (`cfg!(windows)`): where start-up noise exists, and what a batch script is.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use console_domain::ExitStatus;
use console_pty::{Pty, PtyError, PtySize, SpawnSpec};

use crate::support::{
    Probe, Session, TIMEOUT, backend, base_env, fixture, hex, number_after, printable, same_path,
    spec, start, start_spec, transport_processes, wait_for_transport_processes,
};

/// Ends a session whose child has exited, the way the daemon does: `terminate` closes the
/// terminal (on Windows the output has no end before that), then the reader must reach the
/// end of the output.
fn close_and_read_to_end(session: &Session) -> Vec<u8> {
    session.pty.terminate().expect("terminate closes the session");
    assert!(
        session.out.wait_end(TIMEOUT),
        "the reader did not reach the end of the output: {}",
        session.out.dump()
    );
    assert!(session.out.end_is_final(), "after the end, every read must report the end again");
    session.out.snapshot()
}

/// Line `i` of the fixture's `burst` command (must match `burst_line` in the fixture).
fn burst_line(i: usize) -> Vec<u8> {
    let filler: String = (0..54).map(|k| char::from(b'!' + ((i + k) % 94) as u8)).collect();
    format!("{i:07}:{filler}\r\n").into_bytes()
}

// ---------------------------------------------------------------------------------------
// 1. Spawn, exact output, exit codes
// ---------------------------------------------------------------------------------------

/// Spec §5.3 invariant: no terminal byte is dropped or reordered. The helper writes UTF-8
/// text, an SGR sequence, and shell-integration markers; what the reader returns starts with
/// exactly those bytes. Start-up noise of the transport is not part of it.
#[test]
fn c01_output_is_byte_exact_after_startup_noise() {
    let Some(backend) = backend() else { return };
    let chunks: [&[u8]; 4] = [
        "h\u{e9}llo \u{2713} \u{65e5}\u{672c} \u{1f680}\r\n".as_bytes(),
        b"\x1b[38;2;10;20;30mcolour\x1b[m\r\n",
        b"\x1b]133;A\x1b\\$ \x1b]133;B\x1b\\\x1b]7717;console;cmd=bHM=\x07",
        b"<<LAST>>",
    ];
    let hexes: Vec<String> = chunks.iter().map(|chunk| hex(chunk)).collect();
    let mut args = vec!["write"];
    args.extend(hexes.iter().map(String::as_str));
    let session = start(&backend, &args);

    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(0)));
    let out = close_and_read_to_end(&session);
    let expected = chunks.concat();
    assert!(
        out.starts_with(&expected),
        "expected {} but read {}",
        printable(&expected),
        printable(&out)
    );
    // Whatever follows was written by the transport while closing, not by the child; a POSIX
    // pty writes nothing of its own. (`windows::closing_output` pins down what ConPTY adds.)
    let trailing = &out[expected.len()..];
    let noise = session.out.noise();
    if cfg!(windows) {
        assert!(!noise.is_empty(), "the pinned ConPTY writes start-up sequences");
    } else {
        assert!(noise.is_empty(), "a POSIX pty has no start-up noise: {}", printable(&noise));
        assert!(trailing.is_empty(), "nothing but the child's bytes: {}", printable(trailing));
    }
    // The noise was kept out of the stream, not copied.
    assert!(noise.is_empty() || crate::support::find(&out, &noise).is_none());
}

/// Spec §6.2 `Exited(status)`: a child that ends by itself reports its own exit code.
#[test]
fn c01_exit_codes_map_to_code() {
    let Some(backend) = backend() else { return };
    for code in [0, 1, 7, 200] {
        let session = start(&backend, &["exit", &code.to_string()]);
        assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(code)));
        // The status stays available, and waiting again does not block.
        assert_eq!(session.pty.try_wait().expect("try_wait"), Some(ExitStatus::Code(code)));
        assert_eq!(session.pty.wait(Duration::ZERO).expect("wait"), Some(ExitStatus::Code(code)));
        close_and_read_to_end(&session);
    }
}

// ---------------------------------------------------------------------------------------
// 2. Environment and working directory
// ---------------------------------------------------------------------------------------

/// Spec §6.6: the child's environment is exactly the Launch Spec's. Nothing is inherited
/// from the process that spawns it (which, as every test process, has a `PATH`).
#[test]
fn c02_environment_is_exactly_the_spec_and_cwd_is_honoured() {
    let Some(backend) = backend() else { return };
    assert!(std::env::var_os("PATH").is_some(), "this test needs something not to inherit");
    let cwd = tempfile::tempdir().expect("tempdir");
    let mut launch = spec(&["env"]);
    launch.cwd = Some(cwd.path().to_path_buf());
    launch.env.extend([
        (OsString::from("CONSOLE_T_PLAIN"), OsString::from("hello world; a=b \"q\" %x% $y")),
        (OsString::from("CONSOLE_T_UTF8"), OsString::from("h\u{e9}llo \u{2713} \u{65e5}\u{672c}")),
        (OsString::from("CONSOLE_T_EMPTY"), OsString::new()),
        (OsString::from("TERM"), OsString::from("xterm-256color")),
    ]);
    let session = start_spec(&backend, &launch);

    let reported_cwd = String::from_utf8(session.out.report("CWD")).expect("UTF-8 path");
    assert!(
        same_path(Path::new(&reported_cwd), cwd.path()),
        "the child runs in {reported_cwd}, not in {}",
        cwd.path().display()
    );

    let reported = session.out.report("ENV");
    let reported: BTreeSet<String> = reported
        .split(|&byte| byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| String::from_utf8(entry.to_vec()).expect("UTF-8 environment"))
        .collect();
    let expected: BTreeSet<String> = launch
        .env
        .iter()
        .map(|(name, value)| format!("{}={}", name.to_string_lossy(), value.to_string_lossy()))
        .collect();
    assert_eq!(reported, expected, "the environment must be exactly the spec's");
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(0)));
}

// ---------------------------------------------------------------------------------------
// 3. Resize
// ---------------------------------------------------------------------------------------

#[test]
fn c03_resize_is_observed_by_the_child() {
    let Some(backend) = backend() else { return };
    let mut launch = spec(&["watch"]);
    launch.size = PtySize::new(132, 43);
    let session = start_spec(&backend, &launch);
    // The initial size is the spec's.
    session.out.expect("<<SIZE 132x43>>");
    session.out.expect("<<READY>>");
    assert_eq!(session.pty.size(), PtySize::new(132, 43));

    for size in [PtySize::new(100, 30), PtySize::new(40, 10), PtySize::new(200, 60)] {
        let from = session.out.snapshot().len();
        session.pty.resize(size).expect("resize");
        assert_eq!(session.pty.size(), size);
        session.out.expect_from(&format!("<<SIZE {}x{}>>", size.cols, size.rows), from);
    }

    // An invalid size is refused and changes nothing.
    for (cols, rows) in [(0, 24), (80, 0), (40_000, 24)] {
        let error = session.pty.resize(PtySize::new(cols, rows)).expect_err("invalid size");
        assert!(matches!(error, PtyError::InvalidSize { .. }), "{cols}x{rows}: {error:?}");
    }
    assert_eq!(session.pty.size(), PtySize::new(200, 60));
    assert_eq!(session.pty.try_wait().expect("try_wait"), None, "a resize ends nothing");
}

// ---------------------------------------------------------------------------------------
// 4. Interrupt
// ---------------------------------------------------------------------------------------

/// Spec §6.6 "Interrupt": Ctrl-C goes through the terminal, and the terminal delivers
/// SIGINT / `CTRL_C_EVENT` to the foreground program. The program decides what happens: the
/// helper prints a marker and carries on.
#[test]
fn c04_interrupt_delivers_ctrl_c_to_the_foreground_program() {
    let Some(backend) = backend() else { return };
    let mut session = start(&backend, &["watch"]);
    session.out.expect("<<READY>>");

    session.pty.interrupt().expect("interrupt");
    let first = session.out.expect("<<INTERRUPT>>");
    session.pty.interrupt().expect("interrupt again");
    session.out.expect_from("<<INTERRUPT>>", first + 1);

    // Interrupt implies nothing else: the program still runs and still reads its input.
    assert_eq!(session.pty.wait(Duration::from_millis(300)).expect("wait"), None);
    session.input.write_all(b"q").expect("write");
    session.out.expect("<<QUIT>>");
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(0)));
}

/// A program that does nothing about Ctrl-C is ended by it, and the status says so: SIGINT
/// is signal 2, and Windows reports its "ended by Ctrl-C" exit code with the same number.
#[test]
fn c04_interrupt_ends_a_program_that_does_not_handle_it() {
    let Some(backend) = backend() else { return };
    let session = start(&backend, &["idle", "--announce"]);
    session.out.expect("<<IDLE>>");
    session.pty.interrupt().expect("interrupt");
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Signaled(2)));
    close_and_read_to_end(&session);
}

// ---------------------------------------------------------------------------------------
// 5. Terminate and kill
// ---------------------------------------------------------------------------------------

/// Spec §6.6 "Graceful end": a program that handles the hang-up (SIGHUP /
/// `CTRL_CLOSE_EVENT`) gets to react and ends by itself, with its own exit code.
#[test]
fn c05_terminate_ends_a_program_that_handles_the_hangup() {
    let Some(backend) = backend() else { return };
    let session = start(&backend, &["watch"]);
    session.out.expect("<<READY>>");

    let started = Instant::now();
    session.pty.terminate().expect("terminate");
    assert!(started.elapsed() < Duration::from_secs(1), "terminate must not wait");
    // The helper's handler exits with 3: the program ended itself, it was not killed.
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(3)));
    // What the handler wrote on its way out still arrives, and then the output ends.
    assert!(session.out.wait_end(TIMEOUT), "{}", session.out.dump());
    assert!(
        crate::support::find(&session.out.snapshot(), b"<<HANGUP>>").is_some(),
        "{}",
        session.out.dump()
    );
    session.pty.terminate().expect("terminate is idempotent");
    session.pty.kill().expect("kill after the end is not an error");
    assert_eq!(session.pty.try_wait().expect("try_wait"), Some(ExitStatus::Code(3)));
}

/// A program that does nothing about the hang-up is ended by it: the default action of
/// SIGHUP, or Windows ending a process that does not handle `CTRL_CLOSE_EVENT`.
#[test]
fn c05_terminate_ends_a_program_that_does_not_handle_the_hangup() {
    let Some(backend) = backend() else { return };
    let session = start(&backend, &["idle", "--announce"]);
    session.out.expect("<<IDLE>>");
    session.pty.terminate().expect("terminate");
    // SIGHUP is signal 1; Windows reports the same number (see `Pty::try_wait`).
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Signaled(1)));
    assert!(session.out.wait_end(TIMEOUT));
}

/// Spec §6.6 "Forced end", §4.5 "Terminate session": a program that ignores the hang-up
/// survives `terminate` (which never kills), and `kill` ends it **and its grandchild**.
#[test]
fn c05_kill_ends_a_program_that_ignores_the_hangup_and_its_grandchild() {
    let Some(backend) = backend() else { return };
    let session = start(&backend, &["watch", "--stubborn", "--spawn-child"]);
    let grandchild_pid = number_after(&session.out, "GRANDCHILD");
    session.out.expect("<<READY>>");
    let grandchild = Probe::open(grandchild_pid).expect("the grandchild is running");
    // The grandchild says so once it ignores the hang-up itself.
    session.out.expect("<<IDLE>>");

    session.pty.terminate().expect("terminate");
    // Terminate never kills. (Windows itself ends a process stuck in its close handler,
    // but only after about five seconds.)
    assert_eq!(
        session.pty.wait(Duration::from_secs(1)).expect("wait"),
        None,
        "a program that ignores the hang-up must survive terminate"
    );
    assert!(!grandchild.is_gone(), "the grandchild must survive terminate as well");

    let started = Instant::now();
    session.pty.kill().expect("kill");
    assert!(started.elapsed() < Duration::from_secs(1), "kill must not wait");
    // SIGKILL is signal 9; Windows reports job termination with the same number.
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Signaled(9)));
    assert!(grandchild.wait_gone(TIMEOUT), "kill must end the grandchild too");
    session.pty.kill().expect("kill is idempotent");
    assert_eq!(session.pty.try_wait().expect("try_wait"), Some(ExitStatus::Signaled(9)));
    assert!(session.out.wait_end(TIMEOUT), "with everything gone, the output ends");
}

/// `kill` alone, without a `terminate` before it, ends child and grandchild as well.
#[test]
fn c05_kill_needs_no_terminate_first() {
    let Some(backend) = backend() else { return };
    let session = start(&backend, &["watch", "--spawn-child"]);
    let grandchild = Probe::open(number_after(&session.out, "GRANDCHILD")).expect("grandchild");
    session.out.expect("<<READY>>");
    session.out.expect("<<IDLE>>");
    session.pty.kill().expect("kill");
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Signaled(9)));
    assert!(grandchild.wait_gone(TIMEOUT));
    // The session is still to be closed; then the output ends.
    close_and_read_to_end(&session);
}

// ---------------------------------------------------------------------------------------
// 6. End of output
// ---------------------------------------------------------------------------------------

/// A megabyte written right before the child exits arrives complete and in order, and after
/// it the reader reports the end of the output: `Ok(0)`, not an error, and for good.
#[test]
fn c06_a_burst_before_exit_is_not_truncated_and_the_output_ends_once() {
    let Some(backend) = backend() else { return };
    const BYTES: usize = 1024 * 1024;
    let session = start(&backend, &["burst", &BYTES.to_string()]);
    assert_eq!(session.pty.wait(Duration::from_secs(60)).expect("wait"), Some(ExitStatus::Code(0)));
    let out = close_and_read_to_end(&session);

    let expected: Vec<u8> = (0..BYTES / 64).flat_map(burst_line).collect();
    assert_eq!(expected.len(), BYTES);
    if !out.starts_with(&expected) {
        let common = out.iter().zip(&expected).take_while(|(a, b)| a == b).count();
        let context = |bytes: &[u8]| {
            printable(
                &bytes[common.saturating_sub(40).min(bytes.len())..(common + 80).min(bytes.len())],
            )
        };
        panic!(
            "read {} bytes; the first {common} match the {BYTES} written. Around the difference, \
             expected {} but read {}",
            out.len(),
            context(&expected),
            context(&out)
        );
    }
}

// ---------------------------------------------------------------------------------------
// 7. Input
// ---------------------------------------------------------------------------------------

/// 64 KiB of text with two-, three-, and four-byte UTF-8 characters, numbered so that a
/// swap or a loss cannot go unnoticed.
fn input_payload() -> Vec<u8> {
    let mut text = String::new();
    let mut i = 0;
    while text.len() < 64 * 1024 {
        text.push_str(&format!(
            "{i:05} caf\u{e9} \u{2713} \u{65e5}\u{672c}\u{8a9e} \u{1f680} ~!@#$%^&*()_+ "
        ));
        i += 1;
    }
    text.into_bytes()
}

/// Bytes written to the terminal reach the child complete and in order.
#[test]
fn c07_input_reaches_the_child_in_order() {
    let Some(backend) = backend() else { return };
    let mut session = start(&backend, &["echo-input"]);
    session.out.expect("<<READY>>");
    let payload = input_payload();
    assert!(payload.len() >= 64 * 1024);
    session.input.write_all(&payload).expect("write the payload");
    session.input.write_all(b"<<END>>").expect("write the end marker");
    session.input.flush().expect("flush");

    let received = session.out.report("IN");
    if received != payload {
        let common = received.iter().zip(&payload).take_while(|(a, b)| a == b).count();
        panic!(
            "the child received {} bytes, {} were written; the first {common} match. Then \
             expected {:?} but the child got {:?}",
            received.len(),
            payload.len(),
            String::from_utf8_lossy(&payload[common..(common + 60).min(payload.len())]),
            String::from_utf8_lossy(&received[common..(common + 60).min(received.len())]),
        );
    }
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(0)));
}

// ---------------------------------------------------------------------------------------
// 8. Concurrency
// ---------------------------------------------------------------------------------------

/// Twenty sessions at once, each with its own text: every session gets its own text back
/// and nobody else's.
#[test]
fn c08_twenty_concurrent_sessions_do_not_cross_talk() {
    let Some(backend) = backend() else { return };
    const SESSIONS: usize = 20;
    let pids: Vec<u32> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..SESSIONS)
            .map(|i| {
                let backend = &backend;
                scope.spawn(move || {
                    let mut session = start(backend, &["echo-input"]);
                    session.out.expect("<<READY>>");
                    let token = format!("session-{i:02}-{}-", "\u{e9}".repeat(i + 1)).repeat(50);
                    session.input.write_all(token.as_bytes()).expect("write");
                    session.input.write_all(b"<<END>>").expect("write the end marker");
                    let received = session.out.report("IN");
                    assert_eq!(
                        String::from_utf8_lossy(&received),
                        token,
                        "session {i} must receive exactly its own input"
                    );
                    let status = session.pty.wait(TIMEOUT).expect("wait");
                    assert_eq!(status, Some(ExitStatus::Code(0)), "session {i}");
                    let out = close_and_read_to_end(&session);
                    // The output holds this session's report, once.
                    let text = String::from_utf8_lossy(&out);
                    assert_eq!(text.matches("IN.\r\n").count(), 1, "session {i}: {text}");
                    session.pty.pid()
                })
            })
            .collect();
        workers.into_iter().map(|worker| worker.join().expect("session thread")).collect()
    });
    let distinct: BTreeSet<u32> = pids.iter().copied().collect();
    assert_eq!(distinct.len(), SESSIONS, "every session has a child of its own: {pids:?}");
    assert!(
        wait_for_transport_processes(0, TIMEOUT),
        "transport processes left: {:?}",
        transport_processes()
    );
}

// ---------------------------------------------------------------------------------------
// 9. Drop
// ---------------------------------------------------------------------------------------

/// Dropping a `Pty` without ending the session first is a forced end that does not block:
/// no child, no grandchild, and no console host is left, although both programs ignore the
/// graceful end.
#[test]
fn c09_dropping_the_pty_leaves_nothing_behind_and_does_not_block() {
    let Some(backend) = backend() else { return };
    assert!(transport_processes().is_empty(), "before: {:?}", transport_processes());
    let session = start(&backend, &["watch", "--stubborn", "--spawn-child"]);
    let grandchild = Probe::open(number_after(&session.out, "GRANDCHILD")).expect("grandchild");
    session.out.expect("<<READY>>");
    session.out.expect("<<IDLE>>");
    let child = Probe::open(session.pty.pid()).expect("the child is running");
    if cfg!(windows) {
        assert_eq!(transport_processes().len(), 1, "one console host per session");
    }
    let Session { pty, input, out } = session;

    let started = Instant::now();
    drop(pty);
    let dropped = started.elapsed();
    assert!(dropped < Duration::from_millis(100), "drop blocked its caller for {dropped:?}");

    assert!(child.wait_gone(TIMEOUT), "the child is still there");
    assert!(grandchild.wait_gone(TIMEOUT), "the grandchild is still there");
    assert!(
        wait_for_transport_processes(0, TIMEOUT),
        "transport processes left: {:?}",
        transport_processes()
    );
    // The reader, which outlives the `Pty`, reaches the end of the output.
    assert!(out.wait_end(TIMEOUT), "{}", out.dump());
    drop(input);
}

/// The same when nobody ever read the output and the reader is dropped first.
#[test]
fn c09_dropping_an_unread_session_leaves_nothing_behind() {
    let Some(backend) = backend() else { return };
    assert!(transport_processes().is_empty(), "before: {:?}", transport_processes());
    const BYTES: usize = 8 * 1024 * 1024;
    let (pty, reader, input) =
        Pty::spawn(&backend, &spec(&["burst", &BYTES.to_string()])).expect("spawn");
    let child = Probe::open(pty.pid()).expect("the child is running");
    // Nobody reads: the terminal's buffer fills and the child blocks in a write.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(pty.try_wait().expect("try_wait"), None, "the child must be blocked, not done");

    let started = Instant::now();
    drop(reader);
    drop(pty);
    let dropped = started.elapsed();
    drop(input);
    assert!(dropped < Duration::from_millis(100), "drop blocked its caller for {dropped:?}");
    assert!(child.wait_gone(TIMEOUT), "the child is still there");
    assert!(
        wait_for_transport_processes(0, TIMEOUT),
        "transport processes left: {:?}",
        transport_processes()
    );
}

// ---------------------------------------------------------------------------------------
// 10. Spawn errors
// ---------------------------------------------------------------------------------------

#[test]
fn c10_spawn_errors_are_typed() {
    let Some(backend) = backend() else { return };
    let dir = tempfile::tempdir().expect("tempdir");
    let failure = |spec: &SpawnSpec| match Pty::spawn(&backend, spec) {
        Ok(_) => panic!("{spec:?} must not start"),
        Err(error) => error,
    };

    // A program that does not exist.
    let missing =
        dir.path().join(if cfg!(windows) { "no-such-program.exe" } else { "no-such-program" });
    let mut bad = spec(&["exit", "0"]);
    bad.program = missing.clone().into_os_string();
    let error = failure(&bad);
    assert!(matches!(&error, PtyError::ProgramNotFound(path) if *path == missing), "{error:?}");

    // A directory is not a program either.
    bad.program = dir.path().as_os_str().to_owned();
    let error = failure(&bad);
    assert!(matches!(error, PtyError::ProgramNotFound(_)), "{error:?}");

    // A program name that would have to be searched for.
    for relative in ["pty-fixture", "./pty-fixture", "bin/sh"] {
        bad.program = OsString::from(relative);
        let error = failure(&bad);
        assert!(
            matches!(&error, PtyError::ProgramNotAbsolute(path) if path.as_path() == Path::new(relative)),
            "{relative}: {error:?}"
        );
    }

    // A working directory that does not exist, or is a file.
    bad.program = fixture();
    for cwd in [dir.path().join("no-such-directory"), PathBuf::from(fixture())] {
        bad.cwd = Some(cwd.clone());
        let error = failure(&bad);
        assert!(matches!(&error, PtyError::CwdNotFound(path) if *path == cwd), "{error:?}");
    }
    bad.cwd = None;

    // A terminal without rows or columns, or with more than any platform takes.
    for (cols, rows) in [(0, 24), (80, 0), (32_768, 24)] {
        bad.size = PtySize::new(cols, rows);
        let error = failure(&bad);
        assert!(
            matches!(error, PtyError::InvalidSize { cols: c, rows: r } if (c, r) == (cols, rows)),
            "{cols}x{rows}: {error:?}"
        );
    }
    bad.size = PtySize::new(80, 24);

    // An environment that cannot be passed on.
    bad.env = vec![(OsString::from("A=B"), OsString::from("x"))];
    let error = failure(&bad);
    assert!(matches!(error, PtyError::InvalidArgument(_)), "{error:?}");
    bad.env = base_env();

    // A batch script without `cmd.exe` in front of it (Windows), and its POSIX counterpart:
    // a script that is not executable.
    if cfg!(windows) {
        let script = dir.path().join("run.bat");
        std::fs::write(&script, "@echo BATCH-RAN\r\n").expect("write the script");
        bad.program = script.clone().into_os_string();
        bad.args = vec![OsString::from("\"&echo INJECTED")];
        let error = failure(&bad);
        assert!(matches!(&error, PtyError::BatchScript(path) if *path == script), "{error:?}");
        assert!(error.to_string().contains("cmd.exe"), "{error}");
    } else {
        // `exec` refuses it with EACCES, which the error contract types as `AccessDenied`
        // (`PtyError::AccessDenied`, `unix::spawn_error`).
        let script = dir.path().join("run.sh");
        std::fs::write(&script, "#!/bin/sh\necho SCRIPT-RAN\n").expect("write the script");
        bad.program = script.clone().into_os_string();
        let error = failure(&bad);
        assert!(matches!(&error, PtyError::AccessDenied(path) if *path == script), "{error:?}");
    }

    // None of the failures left anything running, and the backend still works afterwards.
    assert!(
        wait_for_transport_processes(0, TIMEOUT),
        "transport processes left: {:?}",
        transport_processes()
    );
    let session = start(&backend, &["exit", "0"]);
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(0)));
}
