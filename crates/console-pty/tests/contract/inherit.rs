//! Contract tests of inherited pipe ends (spec §4.3: the kernel channel is "an anonymous pipe
//! pair or socketpair … created by the session host before the shell starts and passed to it
//! as an inherited handle"; never a named, discoverable endpoint). The same code runs on every
//! platform; the fixture names a pipe end by `InheritedPipe::child_name`.

use std::io::{Read, Write};
use std::sync::mpsc;
use std::time::Duration;

use console_domain::ExitStatus;
use console_pty::{InheritedPipe, Pty, anonymous_pipe};

use crate::support::{Capture, Session, TIMEOUT, backend, hex, spec};

/// Starts the fixture with `args`, handing it `inherited`.
fn start_inheriting(
    backend: &console_pty::PtyBackend,
    args: &[&str],
    inherited: Vec<InheritedPipe>,
) -> Session {
    let (pty, reader, input) =
        Pty::spawn_inheriting(backend, &spec(args), inherited).expect("spawn the fixture");
    Session { pty, input, out: Capture::start(reader) }
}

/// The number by which this process refers to a pipe end (what `child_name` would say).
#[cfg(windows)]
fn name_of<T: std::os::windows::io::AsRawHandle>(end: &T) -> String {
    (end.as_raw_handle() as usize).to_string()
}

/// The number by which this process refers to a pipe end (what `child_name` would say).
#[cfg(unix)]
fn name_of<T: std::os::fd::AsRawFd>(end: &T) -> String {
    end.as_raw_fd().to_string()
}

/// Reads `reader` to its end on a thread and returns what arrived, or `None` if the end did
/// not come within the suite's timeout.
fn read_to_end_within(mut reader: std::io::PipeReader) -> Option<Vec<u8>> {
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut all = Vec::new();
        let outcome = reader.read_to_end(&mut all).map(|_| all);
        let _ = done_tx.send(outcome);
    });
    done_rx.recv_timeout(TIMEOUT).ok().map(|outcome| outcome.expect("read the pipe"))
}

/// The child reads what the parent writes into an inherited read end, while its terminal
/// stays the pseudoterminal: the report arrives on the terminal.
#[test]
fn i01_the_child_reads_an_inherited_pipe() {
    let Some(backend) = backend() else { return };
    let (read, mut write) = anonymous_pipe().expect("pipe");
    let inherited = InheritedPipe::reader(read).expect("inheritable");
    let name = inherited.child_name();
    let session = start_inheriting(&backend, &["pipe-read", &name], vec![inherited]);

    let message = "run 1 \u{e9}\u{65e5}\nline two\n".as_bytes();
    write.write_all(message).expect("write the pipe");
    // The child sees the end of the pipe only once every write end is closed: the parent's
    // copy is the only other one.
    drop(write);
    assert_eq!(session.out.report("PIPE"), message, "{}", session.out.dump());
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(0)));
}

/// The child writes into an inherited write end, and the parent's read end sees the end of
/// the pipe once the child has closed it: the parent kept no copy of the child's end.
#[test]
fn i02_the_child_writes_an_inherited_pipe_and_the_parent_kept_no_copy() {
    let Some(backend) = backend() else { return };
    let (read, write) = anonymous_pipe().expect("pipe");
    let inherited = InheritedPipe::writer(write).expect("inheritable");
    let name = inherited.child_name();
    let message = b"hello\x00\xff from the child";
    let session =
        start_inheriting(&backend, &["pipe-write", &name, &hex(message)], vec![inherited]);

    session.out.expect("<<WROTE>>");
    // The child is still running (it sleeps after closing its end): the end of the pipe can
    // only come from the child's close, not from the child's exit.
    assert_eq!(session.pty.wait(Duration::ZERO).expect("wait"), None);
    let received = read_to_end_within(read).expect("the end of the pipe while the child runs");
    assert_eq!(received, message);
    session.pty.kill().expect("kill");
    assert!(session.pty.wait(TIMEOUT).expect("wait").is_some());
}

/// Exactly the listed ends are inherited: a second pipe the parent holds at the same time is
/// not visible in the child, and neither is the parent's own end of the listed pipe.
#[test]
fn i03_only_the_listed_ends_are_inherited() {
    let Some(backend) = backend() else { return };
    let (listed_read, listed_write) = anonymous_pipe().expect("pipe");
    let (other_read, other_write) = anonymous_pipe().expect("pipe");
    let inherited = InheritedPipe::reader(listed_read).expect("inheritable");
    // The parent's other three ends stay open while the child looks, so that their numbers
    // name them and nothing else.
    let names = [
        inherited.child_name(),
        name_of(&listed_write),
        name_of(&other_read),
        name_of(&other_write),
    ];
    let mut args = vec!["inherited"];
    args.extend(names.iter().map(String::as_str));
    let session = start_inheriting(&backend, &args, vec![inherited]);
    assert_eq!(session.out.report("INH"), [1, 0, 0, 0], "{}", session.out.dump());
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(0)));
    drop((listed_write, other_read, other_write));
}

/// `hand_over` (k0 `rebind`): a pipe end given to the running child arrives **not inheritable**,
/// under the name returned, and works; the caller's copy is closed (the child sees the end of
/// the pipe when the writer closes). POSIX: unsupported, and says so.
#[test]
fn i05_a_pipe_end_handed_to_the_running_child_is_not_inheritable() {
    let Some(backend) = backend() else { return };
    let session = start_inheriting(&backend, &["await-pipe"], Vec::new());
    session.out.expect("<<AWAIT>>");
    let (read, mut write) = anonymous_pipe().expect("pipe");
    let handed =
        session.pty.hand_over(session.pty.pid(), InheritedPipe::reader(read).expect("end"));
    if cfg!(unix) {
        assert!(matches!(handed, Err(console_pty::PtyError::Unsupported(_))), "{handed:?}");
        session.pty.kill().expect("kill");
        return;
    }
    let name = handed.expect("hand over");
    let mut input = session.input;
    input.write_all(format!("{name}\r").as_bytes()).expect("type the name");
    session.out.expect("<<INHERIT 0>>");
    write.write_all(b"after the start").expect("write");
    drop(write);
    assert_eq!(session.out.report("PIPE"), b"after the start", "{}", session.out.dump());
    assert_eq!(session.pty.wait(TIMEOUT).expect("wait"), Some(ExitStatus::Code(0)));
}

/// `hand_over` names only processes of the session: this test process is not one of them.
#[test]
fn i06_hand_over_refuses_a_process_outside_the_session() {
    let Some(backend) = backend() else { return };
    let session = start_inheriting(&backend, &["idle"], Vec::new());
    let (read, _write) = anonymous_pipe().expect("pipe");
    let handed =
        session.pty.hand_over(std::process::id(), InheritedPipe::reader(read).expect("end"));
    if cfg!(unix) {
        assert!(matches!(handed, Err(console_pty::PtyError::Unsupported(_))), "{handed:?}");
    } else {
        assert!(
            matches!(handed, Err(console_pty::PtyError::NotInSession { pid }) if pid == std::process::id()),
            "{handed:?}"
        );
    }
    session.pty.kill().expect("kill");
}

/// A child that inherited pipe ends is contained like any other (spec §6.7): `kill` ends it,
/// and with it its copy of the pipe, so the parent's end sees the end of the pipe.
#[test]
fn i04_an_inheriting_child_is_contained_and_its_ends_close_with_it() {
    let Some(backend) = backend() else { return };
    let (read, _write) = anonymous_pipe().expect("pipe");
    let (back_read, back_write) = anonymous_pipe().expect("pipe");
    let inherited = vec![
        InheritedPipe::reader(read).expect("inheritable"),
        InheritedPipe::writer(back_write).expect("inheritable"),
    ];
    let name = inherited[0].child_name();
    // Blocks reading a pipe whose write end the parent keeps open.
    let session = start_inheriting(&backend, &["pipe-read", &name], inherited);
    assert_eq!(session.pty.wait(Duration::from_millis(300)).expect("wait"), None);
    session.pty.kill().expect("kill");
    assert!(session.pty.wait(TIMEOUT).expect("wait").is_some(), "kill ends the child");
    let rest = read_to_end_within(back_read).expect("the child's write end closed with it");
    assert!(rest.is_empty());
}
