//! What only the Windows implementation has: ConPTY's start-up noise (spec §5.3 "ConPTY
//! caveat" MUST 3), the in-box fallback (spec §11.2), and the review follow-ups of WP M0-04
//! as seen through the product API.

use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant};

use console_domain::ExitStatus;
use console_pty::{PtyBackend, PtyError, PtySize, pin};
use windows::Win32::System::Console::SetConsoleCtrlHandler;
use windows::core::BOOL;

use crate::support::{
    Probe, TIMEOUT, backend, find, hex, printable, spec, start, start_spec, transport_processes,
    wait_for_transport_processes,
};

/// What the pinned console host writes after the child's last byte when the session is
/// closed: it takes back the two modes it asked for at start-up (win32-input-mode and focus
/// reporting). Transport noise as well, at the end of the stream; measured in WP M1-07.
const CLOSING_OUTPUT: &[u8] = b"\x1b[?1004l\x1b[?9001l";

// ---------------------------------------------------------------------------------------
// Start-up noise
// ---------------------------------------------------------------------------------------

/// The pinned console host writes its start-up sequence before the child's first byte. The
/// reader hands it out separately, complete, and it is not in the stream.
#[test]
fn startup_noise_is_handed_out_separately() {
    let Some(backend) = backend() else { return };
    let session = start(&backend, &["write", &hex(b"<<FIRST>>")]);
    session.out.expect("<<FIRST>>");
    assert_eq!(printable(&session.out.noise()), printable(pin::STARTUP_NOISE));
    let out = session.out.snapshot();
    assert!(out.starts_with(b"<<FIRST>>"), "{}", printable(&out));
    assert!(find(&out, pin::STARTUP_NOISE).is_none(), "{}", printable(&out));
}

/// The noise never contains child output: a child whose first bytes are the very same
/// sequence keeps them. Only the console host's own copy, at the head of the stream, is noise.
#[test]
fn startup_noise_never_contains_child_output() {
    let Some(backend) = backend() else { return };
    let written = [pin::STARTUP_NOISE, b"<<FIRST>>"].concat();
    let session = start(&backend, &["write", &hex(&written)]);
    session.out.expect("<<FIRST>>");
    assert_eq!(printable(&session.out.noise()), printable(pin::STARTUP_NOISE));
    let out = session.out.snapshot();
    assert!(
        out.starts_with(&written),
        "the child's own copy of the sequence must stay in the stream: {}",
        printable(&out)
    );
}

/// A child that never writes: the noise is recognized, and nothing of it reaches the stream
/// even when the stream ends right after it.
#[test]
fn startup_noise_of_a_silent_child_is_not_output() {
    let Some(backend) = backend() else { return };
    let session = start(&backend, &["idle"]);
    assert_eq!(session.pty.wait(Duration::from_millis(700)).expect("wait"), None);
    session.pty.kill().expect("kill");
    session.pty.terminate().expect("terminate");
    assert!(session.out.wait_end(TIMEOUT));
    assert_eq!(printable(&session.out.noise()), printable(pin::STARTUP_NOISE));
    assert_eq!(printable(&session.out.snapshot()), printable(CLOSING_OUTPUT));
}

/// What the pinned console host adds after the child's output when the session is closed.
/// Recorded exactly, so that a new pinned version cannot change it unnoticed.
#[test]
fn closing_output_of_the_pinned_build() {
    let Some(backend) = backend() else { return };
    let session = start(&backend, &["write", &hex(b"<<ONLY>>")]);
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(0)));
    session.pty.terminate().expect("terminate");
    assert!(session.out.wait_end(TIMEOUT));
    let out = session.out.snapshot();
    let trailing = out.strip_prefix(b"<<ONLY>>").expect("the child's output comes first");
    assert_eq!(printable(trailing), printable(CLOSING_OUTPUT));
}

// ---------------------------------------------------------------------------------------
// Follow-up 1: the "ignore Ctrl-C" attribute, and the contract for callers
// ---------------------------------------------------------------------------------------

/// A daemon is started detached, in a new process group; Windows sets "ignore Ctrl-C" on
/// such a process and children inherit the attribute. `Pty::spawn` clears it, so the
/// interrupt of spec §6.6 reaches the child anyway.
#[test]
fn interrupt_works_when_the_spawning_process_ignores_ctrl_c() {
    let Some(backend) = backend() else { return };
    // SAFETY: a null handler with `add = true` only sets this process's ignore attribute.
    unsafe { SetConsoleCtrlHandler(None, true) }.expect("ignore Ctrl-C in this process");
    let session = start(&backend, &["watch"]);
    session.out.expect("<<READY>>");
    session.pty.interrupt().expect("interrupt");
    session.out.expect("<<INTERRUPT>>");
}

unsafe extern "system" fn callers_own_handler(_ctrl: u32) -> BOOL {
    true.into()
}

/// The caller's side of the contract: spawning clears the ignore attribute, so a process that
/// shares a console must protect itself with a control handler of its own. Such a handler is
/// not touched by spawning: it is still registered afterwards.
#[test]
fn a_control_handler_installed_by_the_caller_survives_spawning() {
    let Some(backend) = backend() else { return };
    // SAFETY: the handler has the required signature and lives for the whole process.
    unsafe { SetConsoleCtrlHandler(Some(callers_own_handler), true) }.expect("install");
    let session = start(&backend, &["watch"]);
    session.out.expect("<<READY>>");
    session.pty.interrupt().expect("interrupt");
    session.out.expect("<<INTERRUPT>>");
    // Removing a handler fails if it is not registered, so success proves it still was.
    // SAFETY: as above; `add = false` removes the handler again.
    unsafe { SetConsoleCtrlHandler(Some(callers_own_handler), false) }
        .expect("the caller's handler must still be registered after a spawn");
}

// ---------------------------------------------------------------------------------------
// Follow-up 4: batch scripts through the product API
// ---------------------------------------------------------------------------------------

/// What `PtyError::BatchScript` tells the caller to do works: `cmd.exe /d /c <script>`.
#[test]
fn a_batch_script_runs_through_an_explicit_cmd() {
    let Some(backend) = backend() else { return };
    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("hello.bat");
    std::fs::write(&script, "@echo off\r\necho BATCH-%1-RAN\r\nexit /b 5\r\n").expect("write");
    let system_root = std::env::var_os("SystemRoot").expect("SystemRoot");
    let mut launch = spec(&[]);
    launch.program = Path::new(&system_root).join("System32").join("cmd.exe").into_os_string();
    launch.args = vec!["/d".into(), "/c".into(), script.into_os_string(), "arg".into()];
    let session = start_spec(&backend, &launch);
    session.out.expect("BATCH-arg-RAN");
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(5)));
}

// ---------------------------------------------------------------------------------------
// After terminate; the in-box fallback
// ---------------------------------------------------------------------------------------

/// `terminate` closes the pseudoconsole: from then on there is no terminal to resize or to
/// press Ctrl-C in, and the adapter says so with a typed error.
#[test]
fn after_terminate_the_terminal_is_closed() {
    let Some(backend) = backend() else { return };
    let session = start(&backend, &["watch"]);
    session.out.expect("<<READY>>");
    session.pty.terminate().expect("terminate");
    let error = session.pty.resize(PtySize::new(100, 30)).expect_err("resize after terminate");
    assert!(matches!(error, PtyError::Closed), "{error:?}");
    let error = session.pty.interrupt().expect_err("interrupt after terminate");
    assert!(matches!(error, PtyError::Closed), "{error:?}");
    assert_eq!(session.pty.size(), PtySize::new(80, 24), "a failed resize changes nothing");
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(3)));
}

/// The pinned build is the default and is never replaced silently; the in-box build has to
/// be asked for and says that it is degraded (spec §11.2, ADR-111).
#[test]
fn the_inbox_build_is_only_used_on_request_and_is_marked_degraded() {
    let Some(default) = backend() else { return };
    assert!(!default.is_degraded());
    let inbox = PtyBackend::os_builtin().expect("the in-box ConPTY is always available");
    assert!(inbox.is_degraded());
    let PtyBackend::Conpty(api) = &inbox;
    assert_eq!(api.host_path(), None, "the in-box build runs the system console host");
    assert!(api.startup_noise().is_empty());
}

/// The documented fallback works through the same API: a session starts, Ctrl-C and the
/// graceful end arrive, a forced end and a drop leave nothing behind. Its output is not
/// compared byte for byte: the in-box console host re-renders it (ADR-111).
#[test]
fn the_inbox_fallback_runs_sessions() {
    let inbox = PtyBackend::os_builtin().expect("the in-box ConPTY is always available");
    assert!(transport_processes().is_empty(), "before: {:?}", transport_processes());

    let session = start(&inbox, &["watch"]);
    session.out.expect("<<READY>>");
    session.pty.interrupt().expect("interrupt");
    session.out.expect("<<INTERRUPT>>");
    session.pty.resize(PtySize::new(100, 30)).expect("resize");
    session.out.expect("<<SIZE 100x30>>");
    session.pty.terminate().expect("terminate");
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(3)));
    assert!(session.out.wait_end(TIMEOUT), "{}", session.out.dump());
    assert!(session.out.noise().is_empty(), "the in-box build has no separable start-up noise");
    drop(session);

    let session = start(&inbox, &["watch", "--stubborn", "--spawn-child"]);
    let grandchild =
        Probe::open(crate::support::number_after(&session.out, "GRANDCHILD")).expect("grandchild");
    session.out.expect("<<READY>>");
    session.out.expect("<<IDLE>>");
    session.pty.kill().expect("kill");
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Signaled(9)));
    assert!(grandchild.wait_gone(TIMEOUT));

    let started = Instant::now();
    drop(session.pty);
    let dropped = started.elapsed();
    assert!(dropped < Duration::from_millis(100), "drop blocked its caller for {dropped:?}");
    assert!(session.out.wait_end(TIMEOUT));
    assert!(
        wait_for_transport_processes(0, TIMEOUT),
        "console hosts left: {:?}",
        transport_processes()
    );
}

/// An environment without `SystemRoot` is the caller's business: the adapter passes exactly
/// what it is given, even nothing at all.
#[test]
fn an_empty_environment_is_passed_as_it_is() {
    let Some(backend) = backend() else { return };
    let mut launch = spec(&["env"]);
    launch.env = Vec::<(OsString, OsString)>::new();
    let session = start_spec(&backend, &launch);
    let reported = session.out.report("ENV");
    assert!(reported.is_empty(), "{}", printable(&reported));
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(0)));
}

// ---------------------------------------------------------------------------------------
// Review of WP M1-07: cmd.exe arguments, and exit statuses that are not signals
// ---------------------------------------------------------------------------------------

/// Finding 1, through the product API: arguments of `cmd.exe /c` are data. Nothing in them
/// is run, and no variable is expanded.
#[test]
fn cmd_arguments_are_data_not_commands() {
    let Some(backend) = backend() else { return };
    let cwd = tempfile::tempdir().expect("tempdir");
    let hostile = [
        "a&b",
        "&echo INJECTED",
        "x\" & echo INJECTED & \"y",
        "|echo INJECTED",
        ">out.txt",
        "(echo INJECTED)",
        "^&echo INJECTED",
        "%CONSOLE_T_SECRET%",
        "!CONSOLE_T_SECRET!",
        "%SystemRoot%",
        "a b",
        "",
    ];
    let system_root = std::env::var_os("SystemRoot").expect("SystemRoot");
    let mut launch = spec(&[]);
    launch.program = Path::new(&system_root).join("System32").join("cmd.exe").into_os_string();
    launch.cwd = Some(cwd.path().to_path_buf());
    launch.env.push(("CONSOLE_T_SECRET".into(), "EXPANDED".into()));
    launch.args = vec!["/d".into(), "/c".into(), crate::support::fixture(), "args".into()];
    launch.args.extend(hostile.iter().map(OsString::from));
    let session = start_spec(&backend, &launch);

    let received = session.out.report("ARGS");
    let received: Vec<&[u8]> = received.split(|&byte| byte == 0).collect();
    let expected: Vec<&[u8]> = hostile.iter().map(|arg| arg.as_bytes()).chain([&b""[..]]).collect();
    assert_eq!(received, expected, "the arguments must arrive as they were sent");
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(0)));
    let out = session.out.snapshot();
    assert!(find(&out, b"INJECTED").is_none(), "a command ran: {}", printable(&out));
    assert!(find(&out, b"EXPANDED").is_none(), "a variable was expanded: {}", printable(&out));
    assert_eq!(std::fs::read_dir(cwd.path()).expect("read_dir").count(), 0, "a file was made");

    // A line break cannot be made safe: refused, with a typed error.
    launch.args.push("line\nbreak".into());
    let error = console_pty::Pty::spawn(&backend, &launch).map(|_| ()).expect_err("refused");
    assert!(matches!(error, PtyError::InvalidArgument(_)), "{error:?}");
}

/// Finding 3: exit code 1 is a program's own, also when `kill` is called around its exit.
/// Only the job's distinctive exit code is reported as `Signaled(9)`.
#[test]
fn an_exit_code_of_one_is_not_a_kill() {
    let Some(backend) = backend() else { return };
    for _ in 0..5 {
        let session = start(&backend, &["exit", "1"]);
        // As close to the exit as a caller can get, on either side of it.
        session.pty.kill().expect("kill");
        let status = session.pty.wait(TIMEOUT).expect("wait").expect("ended");
        assert!(
            matches!(status, ExitStatus::Code(1) | ExitStatus::Signaled(9)),
            "either the program's own code or the kill, never a mix: {status:?}"
        );
    }
    let session = start(&backend, &["exit", "1"]);
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(1)));
    session.pty.kill().expect("kill after the end");
    assert_eq!(session.pty.try_wait().expect("try_wait"), Some(ExitStatus::Code(1)));
}

/// Finding 3: a program that ends with the console's control-event code without this adapter
/// having sent the event (here: Ctrl-C typed by the user, through the writer) reports that
/// code. `Signaled` is for what `interrupt`, `terminate`, and `kill` did.
#[test]
fn ctrl_c_typed_by_the_user_is_an_exit_code_not_a_signal() {
    use std::io::Write;
    let Some(backend) = backend() else { return };
    let mut session = start(&backend, &["idle", "--announce"]);
    session.out.expect("<<IDLE>>");
    session.input.write_all(b"\x03").expect("type Ctrl-C");
    let control_c_exit = 0xC000_013A_u32 as i32;
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(control_c_exit)));
}
