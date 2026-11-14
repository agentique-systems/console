//! Tests for `console_platform::process` (spec §6.7): alive, kill, wait, and the pinning
//! handle, on child processes of the test.
//!
//! Every process that is killed here was started by the test and is still owned by a
//! `std::process::Child` at that moment, so its ID cannot have been given to another process.
//! IDs that name nobody are chosen so that no process can have them.

mod proc;

use std::io::Read;
use std::process::Stdio;
use std::time::{Duration, Instant};

use console_platform::process::{self, KILLED_EXIT_CODE, ProcessHandle};
use proc::ChildGuard;

/// Generous: the machine may be busy with builds.
const LONG: Duration = Duration::from_secs(30);

/// An ID that is valid everywhere and that no process has: IDs come from small tables on
/// Windows (a multiple of four, far below this), and are at most 2^22 on Linux and 99,998 on
/// macOS.
const NOBODY: u32 = 0x7FFF_FFFC;

/// The helper side of the tests: this binary re-executed in a role.
#[test]
fn helper_entry() {
    let Some(role) = proc::role() else { return };
    match role.as_str() {
        // Stays alive until it is killed (bounded, in case nobody does).
        "sleep" => {
            std::thread::sleep(proc::DETACHED_LIFETIME);
            std::process::exit(0);
        }
        // Exits with code 7 when its standard input is closed.
        "exit7" => {
            let mut sink = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut sink);
            std::process::exit(7);
        }
        other => panic!("unknown helper role {other}"),
    }
}

fn spawn(role: &str) -> ChildGuard {
    let mut command = proc::self_command(role);
    command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    ChildGuard(command.spawn().expect("spawn helper"))
}

/// What `ProcessHandle::wait` reports for a killed child.
fn killed_code() -> i32 {
    if cfg!(windows) { KILLED_EXIT_CODE } else { -9 }
}

#[test]
fn a_child_is_alive_until_it_is_killed() {
    let mut child = spawn("sleep");
    let pid = child.0.id();

    assert!(process::is_alive(pid));
    let handle = ProcessHandle::open(pid).expect("open").expect("the child is running");
    assert_eq!(handle.pid(), pid);
    assert!(handle.is_alive());

    // A wait that times out says so and leaves the process running.
    let start = Instant::now();
    assert_eq!(handle.wait(Duration::from_millis(250)).expect("wait"), None);
    assert!(start.elapsed() >= Duration::from_millis(250), "returned early");
    assert_eq!(handle.wait(Duration::ZERO).expect("wait"), None);
    assert!(handle.is_alive());
    assert!(process::is_alive(pid));
    assert!(child.0.try_wait().expect("try_wait").is_none(), "std agrees: still running");

    process::kill(pid).expect("kill");
    assert_eq!(handle.wait(LONG).expect("wait"), Some(killed_code()));
    assert!(!handle.is_alive());
    // Exited, but not collected yet (and on Windows still held open by `child`): not alive.
    assert!(!process::is_alive(pid));
    assert!(ProcessHandle::open(pid).expect("open").is_none(), "an exited process is not opened");

    // Killing what has already exited is a success, by ID and by handle.
    process::kill(pid).expect("kill of an exited process");
    handle.kill().expect("kill of an exited process through its handle");

    // The exit status was only looked at, not taken: std can still collect it.
    let status = child.0.wait().expect("std wait");
    assert!(!status.success());
    #[cfg(windows)]
    assert_eq!(status.code(), Some(KILLED_EXIT_CODE));
    #[cfg(unix)]
    assert_eq!(std::os::unix::process::ExitStatusExt::signal(&status), Some(9));
}

#[test]
fn a_handle_kills_its_process() {
    let child = spawn("sleep");
    let handle = ProcessHandle::open(child.0.id()).expect("open").expect("running");
    assert!(handle.is_alive());
    handle.kill().expect("kill");
    assert_eq!(handle.wait(LONG).expect("wait"), Some(killed_code()));
    assert!(!handle.is_alive());
    handle.kill().expect("a second kill is a success");
}

#[test]
fn a_handle_outlives_its_process_and_reports_the_exit_code() {
    let mut child = spawn("exit7");
    let pid = child.0.id();
    let handle = ProcessHandle::open(pid).expect("open").expect("running");
    assert_eq!(handle.wait(Duration::from_millis(100)).expect("wait"), None);

    drop(child.0.stdin.take()); // end of input: the helper exits with 7
    assert_eq!(handle.wait(LONG).expect("wait"), Some(7));
    assert!(!handle.is_alive());
    assert_eq!(handle.wait(Duration::ZERO).expect("wait again"), Some(7));

    // std collects the status and closes its own handle; ours keeps pinning the process.
    assert_eq!(child.0.wait().expect("std wait").code(), Some(7));
    drop(child);
    assert!(!handle.is_alive());
    assert_eq!(handle.pid(), pid);
    // Windows keeps the exit code for as long as a handle is open. Elsewhere it went with
    // the status that std collected.
    #[cfg(windows)]
    assert_eq!(handle.wait(Duration::ZERO).expect("wait after reaping"), Some(7));
    #[cfg(unix)]
    assert_eq!(
        handle.wait(Duration::ZERO).expect("wait after reaping"),
        Some(process::EXIT_CODE_UNKNOWN)
    );
    // The process is gone; whoever has its ID now is not touched.
    handle.kill().expect("kill of a process that is long gone");
}

#[test]
fn an_id_that_nobody_has_is_not_a_process() {
    assert!(!process::is_alive(NOBODY));
    assert!(ProcessHandle::open(NOBODY).expect("open").is_none());
    process::kill(NOBODY).expect("nothing to kill is a success");
}

#[test]
fn ids_that_name_no_single_process_are_rejected() {
    // POSIX `kill` reads 0 as "my process group" and negative values (u32::MAX is -1) as
    // groups or "every process". If any of these reached the OS, this test process and its
    // neighbours would be signalled.
    for pid in [0, u32::MAX, u32::MAX - 1, i32::MAX.cast_unsigned() + 1] {
        assert!(!process::is_alive(pid), "{pid}");
        let error = process::kill(pid).expect_err("kill must refuse");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{pid}");
        let error = ProcessHandle::open(pid).expect_err("open must refuse");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{pid}");
    }
    assert!(process::is_alive(std::process::id()), "and nothing was signalled");
}

/// `OpenProcess` ignores the two low bits of the ID. A wrong ID must not act on the process
/// next to it.
#[cfg(windows)]
#[test]
fn a_neighbouring_id_is_not_the_process() {
    let mut child = spawn("sleep");
    let pid = child.0.id();
    assert_eq!(pid % 4, 0, "process IDs are multiples of four");
    let handle = ProcessHandle::open(pid).expect("open").expect("running");
    for neighbour in [pid + 1, pid + 2, pid + 3] {
        assert!(!process::is_alive(neighbour), "{neighbour}");
        assert!(ProcessHandle::open(neighbour).expect("open").is_none(), "{neighbour}");
        process::kill(neighbour).expect("nothing to kill");
    }
    assert_eq!(handle.wait(Duration::from_millis(300)).expect("wait"), None, "untouched");
    assert!(child.0.try_wait().expect("try_wait").is_none());
}

/// The helpers that the other test binaries use are the library's functions.
#[test]
fn the_test_guards_kill_by_id() {
    let child = spawn("sleep");
    let pid = child.0.id();
    assert!(proc::is_alive(pid));
    drop(proc::PidGuard(pid));
    assert!(!proc::is_alive(pid));
}
