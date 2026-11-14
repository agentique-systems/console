//! What only the POSIX implementation has (spec §6.6 "Linux, macOS"). Compile-checked on the
//! Windows development machine; run by CI on Linux and macOS.

use std::io::Read;
use std::time::Duration;

use console_domain::ExitStatus;
use console_pty::Pty;

use crate::support::{TIMEOUT, backend, fixture, spec, start};

/// The value of `name=` in the fixture's `<<TTY …>>` line.
fn field(line: &str, name: &str) -> String {
    let key = format!("{name}=");
    let at = line.find(&key).unwrap_or_else(|| panic!("no {name} in {line:?}")) + key.len();
    line[at..].chars().take_while(|c| c.is_ascii_alphanumeric()).collect()
}

/// Spec §6.6 containment: the child leads a session of its own (so also a process group of
/// its own), and the pty is that session's controlling terminal, with the child's group in
/// the foreground. This is what makes Ctrl-C and SIGHUP reach the session and nothing else.
#[test]
fn the_child_leads_a_session_with_the_pty_as_controlling_terminal() {
    let Some(backend) = backend() else { return };
    let session = start(&backend, &["tty"]);
    let from = session.out.expect("<<TTY ");
    let to = session.out.expect_from(">>", from);
    let out = session.out.snapshot();
    let line = String::from_utf8_lossy(&out[from..to]).into_owned();

    let pid = session.pty.pid().to_string();
    assert_eq!(field(&line, "pid"), pid, "{line}");
    assert_eq!(field(&line, "sid"), pid, "the child must be a session leader: {line}");
    assert_eq!(field(&line, "pgid"), pid, "the child must lead its process group: {line}");
    assert_eq!(field(&line, "tty_sid"), pid, "the pty must belong to the child's session: {line}");
    assert_eq!(field(&line, "fg"), pid, "the child's group must be in the foreground: {line}");
    assert_eq!(field(&line, "dev_tty"), "true", "the child must have a controlling terminal");
    // Spec §6.6 "Encoding: UTF-8 everywhere".
    assert_eq!(field(&line, "utf8"), "true", "the terminal must be in UTF-8 mode: {line}");

    let own_session = rustix::process::getsid(None).expect("getsid").as_raw_nonzero().get();
    assert_ne!(pid, own_session.to_string(), "the session must not be the test's own");
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(0)));
}

/// On Linux a read from the master side fails with `EIO` once every process has closed the
/// terminal side; macOS returns a zero-length read. Either way the reader reports the end of
/// the output as `Ok(0)`, after every byte the child wrote, and keeps reporting it.
#[test]
fn the_end_of_the_output_is_ok_zero_and_never_eio() {
    let Some(backend) = backend() else { return };
    let (pty, mut reader, _input) =
        Pty::spawn(&backend, &spec(&["write", "3c3c444f4e453e3e"])).expect("spawn");
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        // A blocking read on purpose: no timeout here but nextest's.
        match reader.read(&mut buf).expect("the end of the output must not be an error") {
            0 => break,
            n => out.extend_from_slice(&buf[..n]),
        }
    }
    assert_eq!(out, b"<<DONE>>");
    for _ in 0..3 {
        assert_eq!(reader.read(&mut buf).expect("read after the end"), 0);
    }
    assert!(reader.take_startup_noise().is_empty(), "a POSIX pty has no start-up noise");
    assert_eq!(pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(0)));
}

/// A daemon started under `nohup` ignores SIGHUP, and ignored signals stay ignored across
/// `exec`. The adapter restores the default dispositions in the child, so `terminate` and
/// `interrupt` work whatever the spawning process ignores.
#[test]
fn the_child_does_not_inherit_ignored_signals() {
    let Some(backend) = backend() else { return };
    // SAFETY: SIG_IGN is a valid disposition for both signals; this test process has no
    // handlers for them that could be lost.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGINT, libc::SIG_IGN);
    }
    let session = start(&backend, &["idle", "--announce"]);
    session.out.expect("<<IDLE>>");
    session.pty.terminate().expect("terminate");
    assert_eq!(
        session.pty.wait(TIMEOUT).expect("wait"),
        Some(ExitStatus::Signaled(libc::SIGHUP)),
        "SIGHUP must have its default action in the child"
    );

    let session = start(&backend, &["idle", "--announce"]);
    session.out.expect("<<IDLE>>");
    session.pty.interrupt().expect("interrupt");
    assert_eq!(
        session.pty.wait(TIMEOUT).expect("wait"),
        Some(ExitStatus::Signaled(libc::SIGINT)),
        "SIGINT must have its default action in the child"
    );
}

/// Dropping the writer and the reader does not end the session: the `Pty` keeps the master
/// side open (the same rule as on Windows, where the session keeps the input pipe open).
#[test]
fn dropping_the_reader_and_writer_ends_nothing() {
    let Some(backend) = backend() else { return };
    let (pty, reader, input) = Pty::spawn(&backend, &spec(&["idle"])).expect("spawn");
    drop(input);
    drop(reader);
    assert_eq!(pty.wait(Duration::from_secs(1)).expect("wait"), None);
    pty.kill().expect("kill");
    assert_eq!(pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Signaled(libc::SIGKILL)));
}

/// Review finding 5 of WP M1-07: the program in a session inherits nothing but its terminal.
/// A descriptor of the spawning process that is not close-on-exec (as `dup` makes them) is
/// not open in the child.
#[test]
fn the_child_inherits_no_descriptor_but_its_terminal() {
    use std::os::fd::AsRawFd;
    let Some(backend) = backend() else { return };
    let file = std::fs::File::open(fixture()).expect("open some file");
    // SAFETY: `file` is open; `dup` returns a new descriptor without the close-on-exec flag.
    let inheritable = unsafe { libc::dup(file.as_raw_fd()) };
    assert!(inheritable >= 3, "dup failed: {inheritable}");

    let session = start(&backend, &["fds"]);
    let open = session.out.report("FDS");
    // SAFETY: `inheritable` is a descriptor this test owns and closes exactly once.
    unsafe { libc::close(inheritable) };
    assert!(
        open.is_empty(),
        "the child has descriptors {open:?} open (this test left {inheritable} inheritable)"
    );
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(0)));
}
