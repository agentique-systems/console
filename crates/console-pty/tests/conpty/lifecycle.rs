//! Brief items 4–8: resize, Ctrl-C, graceful close, kill, and drop (spec §6.6 containment
//! table: interrupt, graceful end, forced end).

use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use console_pty::conpty::{ConptyApi, ConptyError, ConptySession, KILL_EXIT_CODE};
use windows::Win32::System::Console::SetConsoleCtrlHandler;

use crate::common::{
    Capture, Process, TIMEOUT, Which, assert_no_hosts, both_builds, find, fixture_config,
    host_children, inbox_findings_apply, measure, ms, printable, spawn_fixture,
    wait_for_host_count,
};

/// `STATUS_CONTROL_C_EXIT`: the exit code of a process Windows ends after a console event.
const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;

/// Win32-input-mode encoding of one key event: `CSI Vk ; Sc ; Uc ; Kd ; Cs ; Rc _`.
fn win32_key(vk: u16, sc: u16, uc: u16, down: bool, cs: u32) -> String {
    format!("\x1b[{vk};{sc};{uc};{};{cs};1_", u8::from(down))
}

/// Ctrl-C as a terminal in win32-input-mode sends it: Ctrl down, C down, C up, Ctrl up.
/// `0x11` is VK_CONTROL, `0x43` is the C key, `8` is LEFT_CTRL_PRESSED.
fn win32_ctrl_c() -> String {
    [
        win32_key(0x11, 0x1d, 0, true, 8),
        win32_key(0x43, 0x2e, 3, true, 8),
        win32_key(0x43, 0x2e, 3, false, 8),
        win32_key(0x11, 0x1d, 0, false, 0),
    ]
    .concat()
}

/// The "ignore Ctrl-C" attribute is process-wide. Tests that depend on it hold this lock so
/// they also behave when a runner puts several tests in one process.
fn ctrl_c_attribute() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn read_events(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn wait_for_event(path: &Path, event: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if read_events(path).lines().any(|line| line == event) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------------------
// Item 4: resize
// ---------------------------------------------------------------------------------------

fn resize_is_observed_by_the_child(which: Which, api: &ConptyApi) {
    let dir = tempfile::tempdir().expect("tempdir");
    let events = dir.path().join("events.txt");
    let mut pty =
        spawn_fixture(api, &["watch", "--event-file", events.to_str().expect("utf-8 path")]);
    pty.cap.expect("<<SIZE 80x24>>");
    pty.cap.expect("<<READY>>");

    // The child logs the size it observes to a file, so its clock does not depend on the
    // output pipe. Each size is tried twice: first as a terminal that answers nothing, then
    // as one that answers the cursor-position request (`CSI 6 n`) the host may send.
    const CURSOR_REQUEST: &[u8] = b"\x1b[6n";
    let mut timings = Vec::new();
    let mut unanswered = Vec::new();
    let mut answered = Vec::new();
    let mut requests = 0;
    let sizes = [(100, 30), (40, 10), (120, 40), (90, 20), (60, 15), (80, 24)];
    for (i, (cols, rows)) in sizes.into_iter().enumerate() {
        let answer = i >= 3;
        let from = pty.cap.snapshot().len();
        let started = Instant::now();
        pty.session.resize(cols, rows).expect("resize");
        let size_event = format!("SIZE {cols}x{rows}");
        let mut requested = false;
        // Watch for the request and for the child's observation at the same time.
        while !wait_for_event(&events, &size_event, Duration::from_millis(1)) {
            assert!(
                started.elapsed() < TIMEOUT,
                "the child did not observe {cols}x{rows}; events: {:?}",
                read_events(&events)
            );
            if !requested && pty.cap.wait_for_from(CURSOR_REQUEST, from, Duration::ZERO).is_some() {
                requested = true;
                if answer {
                    pty.input.write_all(b"\x1b[1;1R").expect("answer the request");
                }
            }
        }
        let observed = started.elapsed();
        requested = requested
            || pty.cap.wait_for_from(CURSOR_REQUEST, from, Duration::from_millis(100)).is_some();
        requests += usize::from(requested);
        pty.cap.expect(&format!("<<SIZE {cols}x{rows}>>"));
        if answer { &mut answered } else { &mut unanswered }.push(observed);
        timings.push(format!(
            "{cols}x{rows}: host asked for the cursor position: {requested}, answered: {}, \
             child observed the size after {}",
            requested && answer,
            ms(observed)
        ));
    }
    measure(which, "resize-latency", &timings.join("\n"));
    pty.cap.settle(Duration::from_millis(300), Duration::from_secs(2));
    measure(which, "resize-output", &printable(&pty.cap.snapshot()));
    match which {
        Which::Pinned => {
            // Finding: after every resize the pinned host asks the terminal where the cursor
            // is and holds the resize back until it is told, or for about half a second.
            assert_eq!(requests, sizes.len(), "{timings:?}");
            assert!(unanswered.iter().all(|t| *t > Duration::from_millis(350)), "{timings:?}");
            assert!(answered.iter().all(|t| *t < Duration::from_millis(350)), "{timings:?}");
        }
        Which::Inbox if !inbox_findings_apply("in-box resize behaviour") => {}
        Which::Inbox => {
            assert_eq!(requests, 0, "{timings:?}");
            assert!(unanswered.iter().chain(&answered).all(|t| *t < Duration::from_millis(350)));
        }
    }

    assert!(matches!(pty.session.resize(0, 10), Err(ConptyError::InvalidSize { .. })));
    pty.session.close().expect("close");
    assert!(matches!(pty.session.resize(80, 24), Err(ConptyError::Closed)));
}
both_builds!(resize, super::resize_is_observed_by_the_child);

fn initial_size_environment_and_cwd_reach_the_child(which: Which, api: &ConptyApi) {
    let cwd = tempfile::tempdir().expect("tempdir");
    let mut cfg = fixture_config(&["info", "CONSOLE_TEST_VAR", "PATH"]);
    (cfg.cols, cfg.rows) = (132, 43);
    cfg.cwd = Some(cwd.path().to_path_buf());
    cfg.env = Some(vec![
        (OsString::from("CONSOLE_TEST_VAR"), OsString::from("hello world; a=b \"q\"")),
        (OsString::from("SystemRoot"), std::env::var_os("SystemRoot").expect("SystemRoot")),
    ]);
    let (session, reader, _input) = ConptySession::spawn(api, &cfg).expect("spawn");
    let cap = Capture::start(reader);
    cap.expect("<<INFO-END>>");
    let out = String::from_utf8_lossy(&cap.snapshot()).into_owned();
    assert_eq!(session.wait(TIMEOUT).expect("wait"), Some(0), "{out}");

    let info_at = out.find("<<INFO ").expect("info line");
    let info = &out[info_at..info_at + out[info_at..].find(">>").expect("info end") + 2];
    measure(which, "console-defaults", info);
    assert!(info.contains("size=Some((132, 43))"), "{info}");
    assert!(out.contains("<<ENV CONSOLE_TEST_VAR=hello world; a=b \"q\">>"), "{out}");
    assert!(
        out.contains("<<ENV PATH unset>>"),
        "an explicit environment replaces the caller's: {out}"
    );
    assert!(out.contains("<<ENVCOUNT 2>>"), "{out}");
    let cwd_at = out.find("<<CWD ").expect("cwd line") + 6;
    let reported = &out[cwd_at..cwd_at + out[cwd_at..].find(">>").expect("cwd end")];
    assert!(crate::common::same_file(Path::new(reported), cwd.path()), "{reported}");
}
both_builds!(spawn_config, super::initial_size_environment_and_cwd_reach_the_child);

// ---------------------------------------------------------------------------------------
// Item 5: Ctrl-C and input encoding
// ---------------------------------------------------------------------------------------

/// Spec §6.6 "Interrupt": the byte 0x03 on the input pipe becomes CTRL_C_EVENT in the child.
fn ctrl_c_byte_delivers_ctrl_c_event(which: Which, api: &ConptyApi) {
    let _ctrl_c = ctrl_c_attribute();
    let mut pty = spawn_fixture(api, &["watch"]);
    pty.cap.expect("<<READY>>");
    let sent = Instant::now();
    pty.input.write_all(b"\x03").expect("write Ctrl-C");
    pty.cap.expect("<<CTRL_C>>");
    measure(which, "ctrl-c-byte-latency", &ms(sent.elapsed()));

    // The process survives (the fixture handles the event) and still reads keys.
    pty.input.write_all(b"q").expect("write q");
    pty.cap.expect("<<QUIT>>");
    assert_eq!(pty.session.wait(TIMEOUT).expect("wait"), Some(0));
}
both_builds!(ctrl_c_byte, super::ctrl_c_byte_delivers_ctrl_c_event);

/// The console host asks the terminal for win32-input-mode (`CSI ? 9001 h`). A terminal that
/// honours the request sends key events as `CSI Vk;Sc;Uc;Kd;Cs;Rc _`. This records whether a
/// Ctrl-C sent that way still becomes CTRL_C_EVENT.
fn ctrl_c_in_win32_input_mode(which: Which, api: &ConptyApi) {
    let _ctrl_c = ctrl_c_attribute();
    let mut pty = spawn_fixture(api, &["watch"]);
    pty.cap.expect("<<READY>>");
    pty.input.write_all(win32_ctrl_c().as_bytes()).expect("write Ctrl-C");
    // The pinned build must deliver the event, so it gets the suite's timeout; "the in-box
    // build does not" can only be a fixed wait.
    let wait = if which == Which::Pinned { TIMEOUT } else { Duration::from_secs(3) };
    let delivered = pty.cap.wait_for(b"<<CTRL_C>>", wait).is_some();
    pty.cap.settle(Duration::from_millis(200), Duration::from_secs(1));
    let seen = printable(&pty.cap.snapshot());
    measure(
        which,
        "ctrl-c-win32-input-mode",
        &format!("CTRL_C_EVENT delivered: {delivered}; output: {seen}"),
    );
    match which {
        Which::Pinned => assert!(delivered, "{seen}"),
        Which::Inbox if !inbox_findings_apply("in-box handling of win32-input-mode") => {}
        // Finding: the in-box host of build 19045 predates win32-input-mode. It never asks
        // for it, and it drops these sequences without a trace.
        Which::Inbox => {
            assert!(!delivered, "{seen}");
            assert!(!seen.contains("<<KEY"), "{seen}");
        }
    }
}
both_builds!(ctrl_c_win32, super::ctrl_c_in_win32_input_mode);

/// A program that turned off ENABLE_PROCESSED_INPUT (a full-screen program) gets Ctrl-C as a
/// key event instead, whichever way the terminal encodes it; plain text arrives as keys too.
fn raw_mode_program_reads_ctrl_c_as_a_key(which: Which, api: &ConptyApi) {
    let mut pty = spawn_fixture(api, &["watch", "--raw"]);
    pty.cap.expect("<<READY>>");

    // What must arrive is waited for with the suite's timeout, not hoped for within a quiet
    // period: on a machine without a free core the console host has taken longer than the
    // settle time to deliver a key (seen once under synthetic load, WP M1-07 round 2). Only
    // what must *not* arrive gets a short, fixed wait.
    pty.input.write_all(b"\x03").expect("write the byte");
    let byte_key = pty.cap.wait_for(b"uc=3 ", TIMEOUT);
    pty.cap.settle(Duration::from_millis(200), Duration::from_secs(1));
    let after_byte = pty.cap.snapshot().len();

    pty.input.write_all(win32_ctrl_c().as_bytes()).expect("write the win32 form");
    let win32_wait = if which == Which::Pinned { TIMEOUT } else { Duration::from_secs(3) };
    let win32_key_at = pty.cap.wait_for_from(b"uc=3 ", after_byte, win32_wait);
    pty.cap.settle(Duration::from_millis(200), Duration::from_secs(1));
    let after_win32 = pty.cap.snapshot().len();

    pty.input.write_all("aé".as_bytes()).expect("write text");
    // The key-down of the second character; its key-up follows within the settle time.
    pty.cap.wait_for_from(b"uc=233 ", after_win32, TIMEOUT);
    pty.cap.settle(Duration::from_millis(300), Duration::from_secs(2));

    let out = pty.cap.snapshot();
    let keys = |bytes: &[u8]| -> Vec<String> {
        String::from_utf8_lossy(bytes)
            .split("<<")
            .filter(|part| part.starts_with("KEY "))
            .map(|part| part.split(">>").next().unwrap_or_default().to_owned())
            .collect()
    };
    measure(
        which,
        "raw-mode-keys",
        &format!(
            "0x03 byte -> {:?}\nwin32-input Ctrl-C -> {:?}\n\"a\u{e9}\" as UTF-8 -> {:?}",
            keys(&out[..after_byte]),
            keys(&out[after_byte..after_win32]),
            keys(&out[after_win32..]),
        ),
    );
    assert!(
        find(&out, b"<<CTRL_C>>").is_none(),
        "raw mode must not raise the event: {}",
        printable(&out)
    );
    assert!(byte_key.is_some(), "the 0x03 byte must arrive as a key: {}", printable(&out));
    match which {
        Which::Pinned => assert!(win32_key_at.is_some(), "{}", printable(&out)),
        Which::Inbox if !inbox_findings_apply("in-box handling of win32-input-mode") => {}
        // Finding: dropped by the in-box host (see `ctrl_c_in_win32_input_mode`).
        Which::Inbox => assert!(win32_key_at.is_none(), "{}", printable(&out)),
    }
    let text_keys = keys(&out[after_win32..]);
    assert!(
        text_keys.iter().any(|key| key.contains("down=1") && key.contains("uc=97 ")),
        "{text_keys:?}"
    );
    assert!(
        text_keys.iter().any(|key| key.contains("down=1") && key.contains("uc=233 ")),
        "{text_keys:?}"
    );
}
both_builds!(raw_input, super::raw_mode_program_reads_ctrl_c_as_a_key);

/// The daemon is started detached, in a new process group. Windows sets "ignore Ctrl-C" on
/// such a process and children inherit the attribute, so without a countermeasure in `spawn`
/// the interrupt of spec §6.6 would do nothing in every session.
fn ctrl_c_works_when_the_spawning_process_ignores_ctrl_c(_which: Which, api: &ConptyApi) {
    let _ctrl_c = ctrl_c_attribute();
    // SAFETY: a null handler with `add = true` only sets this process's ignore attribute.
    unsafe { SetConsoleCtrlHandler(None, true) }.expect("ignore Ctrl-C in this process");
    let mut pty = spawn_fixture(api, &["watch"]);
    pty.cap.expect("<<READY>>");
    pty.input.write_all(b"\x03").expect("write Ctrl-C");
    pty.cap.expect("<<CTRL_C>>");
}
both_builds!(ctrl_c_ignoring_parent, super::ctrl_c_works_when_the_spawning_process_ignores_ctrl_c);

/// The pinned host sends a DA1 query (`CSI c`) at startup. This checks what happens to the
/// terminal's reply: it must be consumed by the host, not typed into the child.
fn da1_reply_at_startup(which: Which, api: &ConptyApi) {
    let mut pty = spawn_fixture(api, &["watch", "--raw"]);
    pty.cap.expect("<<READY>>");
    pty.cap.settle(Duration::from_millis(200), Duration::from_secs(1));
    let before = pty.cap.snapshot().len();
    // What Windows Terminal answers.
    pty.input.write_all(b"\x1b[?61;4;6;7;14;21;22;23;24;28;32;42c").expect("write the reply");
    pty.cap.settle(Duration::from_millis(400), Duration::from_secs(2));
    let after = pty.cap.snapshot();
    let leaked = String::from_utf8_lossy(&after[before..]).matches("<<KEY down=1").count();
    measure(which, "da1-reply", &format!("key-down events the child saw for the reply: {leaked}"));
    // The pinned host asked, so it consumes the answer. The in-box host never asked, yet it
    // filters a DA1 reply out of the input as well. Either way the program sees nothing.
    assert_eq!(leaked, 0, "{}", printable(&after[before..]));
}
both_builds!(da1_reply, super::da1_reply_at_startup);

// ---------------------------------------------------------------------------------------
// Item 6: graceful close
// ---------------------------------------------------------------------------------------

/// Spec §6.6 "Graceful end": ClosePseudoConsole delivers CTRL_CLOSE_EVENT. With a reader
/// draining the output, the close call returns, the child ends, and the stream ends.
fn close_delivers_ctrl_close_event(which: Which, api: &ConptyApi) {
    let dir = tempfile::tempdir().expect("tempdir");
    let events = dir.path().join("events.txt");
    let mut pty =
        spawn_fixture(api, &["watch", "--event-file", events.to_str().expect("utf-8 path")]);
    pty.cap.expect("<<READY>>");

    let started = Instant::now();
    pty.session.close().expect("close");
    let call_returned = started.elapsed();
    assert!(
        call_returned < Duration::from_secs(1),
        "close() itself must never block: {call_returned:?}"
    );
    assert!(
        pty.session.wait_closed(TIMEOUT),
        "ClosePseudoConsole did not return with a draining reader"
    );
    let closed = started.elapsed();
    let code = pty.session.wait(TIMEOUT).expect("wait").expect("the child must end after a close");
    let exited = started.elapsed();
    assert!(pty.cap.wait_eof(TIMEOUT), "the output stream must end after a close");
    let eof = started.elapsed();

    assert!(
        wait_for_event(&events, "CTRL_CLOSE", TIMEOUT),
        "the child must receive CTRL_CLOSE_EVENT; events: {:?}",
        read_events(&events)
    );
    let marker_on_console = find(&pty.cap.snapshot(), b"<<CTRL_CLOSE>>").is_some();
    measure(
        which,
        "close-with-reader",
        &format!(
            "ClosePseudoConsole returned after {}; child exited after {} with code {code:#x}; \
             end of stream after {}; output written by the child's close handler arrived: \
             {marker_on_console}",
            ms(closed),
            ms(exited),
            ms(eof)
        ),
    );
    assert_eq!(code, STATUS_CONTROL_C_EXIT);
    pty.session.close().expect("close is idempotent");
    assert!(pty.session.wait_closed(Duration::ZERO));
    drop(pty);
    assert!(wait_for_host_count(0, TIMEOUT), "{:?}", host_children());
}
both_builds!(close_with_reader, super::close_delivers_ctrl_close_event);

/// The hazard this wrapper is built around: nobody reads the output (the daemon applies
/// backpressure, spec §6.4) while the child keeps writing, and the session is closed.
/// The in-box ClosePseudoConsole of this Windows build then blocks; the pinned one does not.
/// Either way `close()` returns at once, and draining the output lets the close complete.
fn close_without_a_draining_reader(which: Which, api: &ConptyApi) {
    let dir = tempfile::tempdir().expect("tempdir");
    let events = dir.path().join("events.txt");
    let mut cfg = fixture_config(&["spam", "--event-file"]);
    cfg.args.push(events.as_os_str().to_owned());
    let (mut session, reader, _input) = ConptySession::spawn(api, &cfg).expect("spawn");
    // Nobody reads: the pipe fills and the console host blocks on its next write.
    std::thread::sleep(Duration::from_secs(1));

    let started = Instant::now();
    session.close().expect("close");
    let call_returned = started.elapsed();
    assert!(
        call_returned < Duration::from_secs(1),
        "close() itself must never block: {call_returned:?}"
    );
    let returned_undrained = session.wait_closed(Duration::from_secs(4));
    let undrained = started.elapsed();

    // Now drain. Whatever state the close was in, it must complete.
    let drain_started = Instant::now();
    let cap = Capture::start(reader);
    assert!(
        session.wait_closed(TIMEOUT),
        "ClosePseudoConsole did not return once the output was drained"
    );
    let drained = drain_started.elapsed();
    let code = session.wait(TIMEOUT).expect("wait").expect("the child must end");
    assert!(cap.wait_eof(TIMEOUT), "the output stream must end");
    let got_event = wait_for_event(&events, "CTRL_CLOSE", Duration::from_secs(1));
    measure(
        which,
        "close-without-reader",
        &format!(
            "ClosePseudoConsole returned while nobody read the output: {returned_undrained} \
             (waited {}); after draining started it took {}; child exit code {code:#x}; \
             child saw CTRL_CLOSE_EVENT: {got_event}",
            ms(undrained),
            ms(drained)
        ),
    );
    match which {
        Which::Pinned => assert!(returned_undrained, "the pinned ClosePseudoConsole does not wait"),
        // In-box ClosePseudoConsole stopped waiting for the console host in build 26100.
        Which::Inbox if !inbox_findings_apply("a blocking in-box ClosePseudoConsole") => {}
        Which::Inbox => assert!(
            !returned_undrained,
            "in-box ClosePseudoConsole on this Windows build is expected to block until the \
             output is drained; if it no longer does, update ADR-111"
        ),
    }
    drop(session);
    assert!(wait_for_host_count(0, TIMEOUT), "{:?}", host_children());
}
both_builds!(close_without_reader, super::close_without_a_draining_reader);

/// How long Windows lets a process sit in its CTRL_CLOSE_EVENT handler before ending it.
/// This bounds how long a graceful end can take (spec §6.6) before `kill` is needed.
fn close_grace_period(which: Which, api: &ConptyApi) {
    let dir = tempfile::tempdir().expect("tempdir");
    let events = dir.path().join("events.txt");
    let mut pty = spawn_fixture(
        api,
        &[
            "watch",
            "--close-delay-ms",
            "60000",
            "--event-file",
            events.to_str().expect("utf-8 path"),
        ],
    );
    pty.cap.expect("<<READY>>");
    let started = Instant::now();
    pty.session.close().expect("close");
    assert!(wait_for_event(&events, "CTRL_CLOSE", TIMEOUT), "CTRL_CLOSE_EVENT was not delivered");
    let code = pty
        .session
        .wait(Duration::from_secs(30))
        .expect("wait")
        .expect("Windows must end a process that does not return from its close handler");
    let grace = started.elapsed();
    let closed = pty.session.wait_closed(TIMEOUT);
    measure(
        which,
        "close-grace-period",
        &format!(
            "a child stuck in its handler was ended after {} with code {code:#x}; ClosePseudoConsole returned: {closed}",
            ms(grace)
        ),
    );
    assert!(!read_events(&events).contains("CTRL_CLOSE_HANDLER_RETURNED"));
    assert!(closed);
    assert!(grace > Duration::from_secs(2) && grace < Duration::from_secs(15), "{grace:?}");
}
both_builds!(close_grace, super::close_grace_period);

// ---------------------------------------------------------------------------------------
// Item 7: kill
// ---------------------------------------------------------------------------------------

/// Spec §6.6 "Forced end": TerminateJobObject ends the child and everything it started.
fn kill_ends_child_and_grandchild(which: Which, api: &ConptyApi) {
    let pty = spawn_fixture(api, &["spawn-child"]);
    let at = pty.cap.expect("<<GRANDCHILD ");
    pty.cap.expect(">>\r\n");
    let out = pty.cap.snapshot();
    let digits: String =
        out[at + 13..].iter().take_while(|b| b.is_ascii_digit()).map(|&b| b as char).collect();
    let grandchild_pid: u32 = digits.parse().expect("grandchild pid");
    let grandchild = Process::open(grandchild_pid).expect("the grandchild is running");
    assert_eq!(grandchild.wait(Duration::from_millis(200)), None, "grandchild alive before kill");
    assert_eq!(pty.session.try_wait().expect("try_wait"), None, "child alive before kill");

    let started = Instant::now();
    pty.session.kill().expect("kill");
    let child_code = pty.session.wait(TIMEOUT).expect("wait");
    let grandchild_code = grandchild.wait(TIMEOUT);
    measure(which, "kill", &format!("child and grandchild gone after {}", ms(started.elapsed())));
    assert_eq!(child_code, Some(KILL_EXIT_CODE), "the child's exit code is retrievable");
    assert_eq!(grandchild_code, Some(KILL_EXIT_CODE), "the grandchild is in the job too");
    assert_eq!(pty.session.try_wait().expect("try_wait"), Some(KILL_EXIT_CODE));
    pty.session.kill().expect("kill is idempotent");
}
both_builds!(kill, super::kill_ends_child_and_grandchild);

/// A child that ends by itself reports its exit code. Records whether the output stream ends
/// on its own in that case, or only once the pseudoconsole is closed.
fn natural_exit_code_is_retrievable(which: Which, api: &ConptyApi) {
    let mut pty = spawn_fixture(api, &["exit", "7"]);
    assert_eq!(pty.session.wait(TIMEOUT).expect("wait"), Some(7));
    assert_eq!(pty.session.try_wait().expect("try_wait"), Some(7));
    let eof_without_close = pty.cap.wait_eof(Duration::from_secs(2));
    pty.session.close().expect("close");
    assert!(pty.session.wait_closed(TIMEOUT));
    assert!(pty.cap.wait_eof(TIMEOUT), "closing must end the stream");
    measure(
        which,
        "natural-exit",
        &format!("output stream ended by itself after the child exited: {eof_without_close}"),
    );
    assert!(!eof_without_close, "the session keeps the console host alive until it is closed");
}
both_builds!(natural_exit, super::natural_exit_code_is_retrievable);

// ---------------------------------------------------------------------------------------
// Item 8: dropping everything without an explicit close
// ---------------------------------------------------------------------------------------

/// Dropping the `InputWriter` alone must not end the session ("no unintended process
/// termination"). Measured in this work package with a writer that owned the pipe: the pinned
/// host reacts to end-of-input by ending the child with 0xC000013A within milliseconds, while
/// the in-box host ignores it. The session therefore keeps the input pipe open itself.
fn dropping_only_the_input_writer(which: Which, api: &ConptyApi) {
    let (session, reader, input) =
        ConptySession::spawn(api, &fixture_config(&["watch"])).expect("spawn");
    let cap = Capture::start(reader);
    cap.expect("<<READY>>");
    drop(input);
    let exit = session.wait(Duration::from_secs(3)).expect("wait");
    let eof = cap.wait_eof(Duration::from_millis(300));
    measure(
        which,
        "input-writer-dropped",
        &format!("child exit code within 3 s: {exit:x?}; output stream ended: {eof}"),
    );
    assert_eq!((exit, eof), (None, false), "the session must keep running");
}
both_builds!(input_writer_dropped, super::dropping_only_the_input_writer);

fn dropping_an_idle_session_leaks_nothing(which: Which, api: &ConptyApi) {
    assert_no_hosts("before");
    let (session, reader, input) =
        ConptySession::spawn(api, &fixture_config(&["spawn-child"])).expect("spawn");
    let cap = Capture::start(reader);
    cap.expect("<<GRANDCHILD ");
    assert_eq!(host_children().len(), 1);
    let child = Process::open(session.pid()).expect("child is running");

    let started = Instant::now();
    drop(session);
    let dropped = started.elapsed();
    drop(input);
    assert!(wait_for_host_count(0, TIMEOUT), "console host leaked: {:?}", host_children());
    let host_gone = started.elapsed();
    assert_eq!(child.wait(TIMEOUT), Some(KILL_EXIT_CODE), "drop is a forced end");
    assert!(cap.wait_eof(TIMEOUT), "the stream ends when the session is dropped");
    measure(
        which,
        "drop-with-reader",
        &format!("drop took {}; console host gone after {}", ms(dropped), ms(host_gone)),
    );
}
both_builds!(drop_idle, super::dropping_an_idle_session_leaks_nothing);

/// Worst case: the child floods, nobody ever reads, and everything is dropped — in both
/// orders. Nothing may hang and no console host may survive.
fn dropping_an_unread_flooding_session_leaks_nothing(which: Which, api: &ConptyApi) {
    assert_no_hosts("before");
    for reader_first in [true, false] {
        let (session, reader, input) =
            ConptySession::spawn(api, &fixture_config(&["spam"])).expect("spawn");
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(host_children().len(), 1);
        let child = Process::open(session.pid()).expect("child is running");

        let started = Instant::now();
        if reader_first {
            drop(reader);
            drop(session);
        } else {
            // The reader exists but is never read: the session must discard the output itself.
            drop(session);
            drop(reader);
        }
        let dropped = started.elapsed();
        drop(input);
        assert!(wait_for_host_count(0, TIMEOUT), "console host leaked: {:?}", host_children());
        assert_eq!(child.wait(TIMEOUT), Some(KILL_EXIT_CODE));
        measure(
            which,
            if reader_first { "drop-unread-reader-first" } else { "drop-unread-session-first" },
            &format!(
                "drop took {}; console host gone after {}",
                ms(dropped),
                ms(started.elapsed())
            ),
        );
        assert!(dropped < Duration::from_secs(8), "drop must be bounded: {dropped:?}");
    }
}
both_builds!(drop_unread, super::dropping_an_unread_flooding_session_leaks_nothing);
