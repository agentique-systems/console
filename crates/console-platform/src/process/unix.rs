//! Linux and macOS: process queries (spec §6.7).
//!
//! * A process that has exited but has not been reaped (a zombie) still has its ID, and
//!   `kill(pid, 0)` still succeeds for it. It is not running, so the process table is asked as
//!   well: `/proc/<pid>/stat` on Linux, `proc_pidinfo` on macOS.
//! * **Pinning.** Linux has `pidfd_open` since kernel 5.3: a descriptor that refers to one
//!   process forever, becomes readable when it ends, and can be signalled without naming a
//!   PID. Everywhere else the process is identified by its PID and start time, both read from
//!   the process table, and checked again before every action.
//! * **Exit status.** Only the parent can read it. `waitid` with `WNOWAIT` reads it without
//!   reaping, so a `std::process::Child` for the same process keeps working.
//!
//! Signals are only ever sent to a positive `pid_t`: zero and negative values address process
//! groups, and are rejected before this module is reached ([`super::validate`]) and again by
//! [`pid_of`]. A handle that could not be pinned (no `pidfd`, no start time) sends nothing.
//!
//! # What only a run on Linux and macOS can show (pending CI)
//!
//! This file is compile-checked on the Windows development machine. Besides running the
//! tests, CI must exercise what they cannot reach on an ordinary machine: the fallback when
//! `pidfd_open` is unavailable (a kernel before 5.3, or a seccomp filter); what
//! `proc_pidinfo` answers for a zombie on macOS (assumed: `ESRCH`, or the status `SZOMB`);
//! and `waitid` with `WNOWAIT` on both systems (the status stays for `std::process::Child`).

use std::io;
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, kill_process, test_kill_process, waitid,
};

use super::{EXIT_CODE_UNKNOWN, Identity, StartTime, identify};

/// See [`super::cpu_time`].
pub(super) fn cpu_time() -> io::Result<Duration> {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::ProcessCPUTime);
    let seconds = u64::try_from(time.tv_sec).unwrap_or(0);
    let nanos = u32::try_from(time.tv_nsec).unwrap_or(0);
    Ok(Duration::new(seconds, nanos))
}

/// How often a process without a `pidfd` is looked at while waiting for it.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// What the process table says about a PID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    /// The process is running.
    Running(StartTime),
    /// No such process, or it has exited and waits to be reaped.
    Gone,
    /// The process table cannot be read for this process.
    Unknown,
}

/// A pinned process.
pub(super) struct Handle {
    pid: Pid,
    pin: Pin,
}

/// What keeps a [`Handle`] on its process.
enum Pin {
    /// A `pidfd`: no reuse hazard at all.
    #[cfg(target_os = "linux")]
    PidFd(std::os::fd::OwnedFd),
    /// The start time the process had when the handle was opened. `None` is the unpinned
    /// handle: the process table could not be read for this process (see [`probe`] and the
    /// documentation of the parent module), so nothing but the PID is known. Such a handle
    /// answers like the bare PID and never signals.
    ///
    /// Every use goes through [`identify`]: a signal needs the same start time in the table
    /// again, at that moment. A table that cannot be read then proves nothing.
    StartTime(Option<StartTime>),
}

/// `pid` as a `pid_t` that names exactly one process: strictly positive.
fn pid_of(pid: u32) -> io::Result<Pid> {
    i32::try_from(pid).ok().filter(|&raw| raw > 0).and_then(Pid::from_raw).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{pid} is not the ID of a single process"),
        )
    })
}

/// "No such process" is success for a kill.
fn gone_is_ok(result: rustix::io::Result<()>) -> io::Result<()> {
    match result {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(errno) => Err(errno.into()),
    }
}

/// Reads the state and start time of a process from `/proc/<pid>/stat`.
#[cfg(target_os = "linux")]
fn probe(pid: Pid) -> Probe {
    match std::fs::read(format!("/proc/{}/stat", pid.as_raw_nonzero())) {
        Ok(stat) => parse_stat(&stat).unwrap_or(Probe::Unknown),
        // The process ended while the file was being read.
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Probe::Gone,
        // No entry, on a system that has a process file system at all.
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                && std::path::Path::new("/proc/self/stat").exists() =>
        {
            Probe::Gone
        }
        Err(_) => Probe::Unknown,
    }
}

/// Parses `/proc/<pid>/stat`: `pid (comm) state ppid … starttime …` (proc(5)). The command
/// name may contain spaces and parentheses, so fields are counted from the last `)`.
#[cfg(any(target_os = "linux", test))]
fn parse_stat(stat: &[u8]) -> Option<Probe> {
    let after_name = stat.iter().rposition(|&byte| byte == b')')? + 1;
    let mut fields = std::str::from_utf8(stat.get(after_name..)?).ok()?.split_ascii_whitespace();
    // Field 3 is the state; field 22 is the start time in clock ticks since boot.
    let state = fields.next()?;
    let start: u64 = fields.nth(18)?.parse().ok()?;
    // Z: zombie. X and x: dead, about to disappear.
    Some(if matches!(state, "Z" | "X" | "x") { Probe::Gone } else { Probe::Running((start, 0)) })
}

/// Reads the state and start time of a process with `proc_pidinfo`.
#[cfg(target_os = "macos")]
fn probe(pid: Pid) -> Probe {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is writable for `size` bytes, which is the size of the structure that
    // the PROC_PIDTBSDINFO flavour fills in.
    let written = unsafe {
        libc::proc_pidinfo(
            pid.as_raw_nonzero().get(),
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written == size {
        // SAFETY: the structure was zero-initialised (valid for a structure of integers and
        // byte arrays) and then filled in completely by the kernel.
        let info = unsafe { info.assume_init() };
        if info.pbi_status == libc::SZOMB {
            Probe::Gone
        } else {
            Probe::Running((info.pbi_start_tvsec, info.pbi_start_tvusec))
        }
    } else if io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        // No such process, or a zombie: the call does not describe those.
        Probe::Gone
    } else {
        // Typically EPERM: the process belongs to another user.
        Probe::Unknown
    }
}

/// Other POSIX systems: no process table that this module knows how to read.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn probe(_pid: Pid) -> Probe {
    Probe::Unknown
}

/// `None` when no process with this ID is running; otherwise its start time, if known.
fn running(pid: Pid) -> Option<Option<StartTime>> {
    // Signal 0 checks existence and permission without sending anything. Every error other
    // than "no such process" (in practice EPERM) means that the process exists.
    if matches!(test_kill_process(pid), Err(Errno::SRCH)) {
        return None;
    }
    match probe(pid) {
        Probe::Gone => None,
        Probe::Running(start) => Some(Some(start)),
        Probe::Unknown => Some(None),
    }
}

/// See [`super::is_alive`].
pub(super) fn is_alive(pid: u32) -> bool {
    pid_of(pid).is_ok_and(|pid| running(pid).is_some())
}

/// Waits up to `timeout` for the process behind a `pidfd` to end: the descriptor becomes
/// readable at that moment, also when the process stays a zombie.
#[cfg(target_os = "linux")]
fn poll_exited(fd: &std::os::fd::OwnedFd, timeout: Duration) -> io::Result<bool> {
    use std::os::fd::AsRawFd;

    let start = Instant::now();
    loop {
        // Whole milliseconds, rounded up. A timeout beyond what one call can express (24
        // days) is waited for in pieces.
        let left = timeout.saturating_sub(start.elapsed());
        let milliseconds =
            libc::c_int::try_from(left.as_nanos().div_ceil(1_000_000)).unwrap_or(libc::c_int::MAX);
        let mut entry = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: `entry` is one valid `pollfd` for an open descriptor, and the count is 1.
        match unsafe { libc::poll(&raw mut entry, 1, milliseconds) } {
            // The clock decides whether the time is over, not the timer behind `poll`.
            0 if start.elapsed() >= timeout => return Ok(false),
            0 => {}
            ready if ready > 0 => return Ok(true),
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

/// The exit code of a process that has ended, as [`super::ProcessHandle::wait`] documents it.
fn exit_code(id: WaitId<'_>) -> i32 {
    // NOWAIT leaves the status in place for whoever owns the child.
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    match waitid(id, options) {
        Ok(Some(status)) => status
            .exit_status()
            .or_else(|| status.terminating_signal().map(|signal| -signal))
            .unwrap_or(EXIT_CODE_UNKNOWN),
        // ECHILD: not a child of this process, or somebody has already reaped it.
        Ok(None) | Err(_) => EXIT_CODE_UNKNOWN,
    }
}

impl Handle {
    /// See [`super::ProcessHandle::open`].
    pub(super) fn open(pid: u32) -> io::Result<Option<Self>> {
        let pid = pid_of(pid)?;
        #[cfg(target_os = "linux")]
        match rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()) {
            // A descriptor also opens for a zombie, which is not a running process.
            Ok(fd) if poll_exited(&fd, Duration::ZERO)? => return Ok(None),
            Ok(fd) => return Ok(Some(Self { pid, pin: Pin::PidFd(fd) })),
            Err(Errno::SRCH) => return Ok(None),
            // A kernel before 5.3, or a sandbox that filters the call: use the start time.
            Err(Errno::NOSYS | Errno::PERM) => {}
            Err(errno) => return Err(errno.into()),
        }
        Ok(running(pid).map(|start| Self { pid, pin: Pin::StartTime(start) }))
    }

    /// See [`super::ProcessHandle::is_pinned`].
    pub(super) fn is_pinned(&self) -> bool {
        match &self.pin {
            #[cfg(target_os = "linux")]
            Pin::PidFd(_) => true,
            Pin::StartTime(start) => start.is_some(),
        }
    }

    /// See [`super::ProcessHandle::is_alive`].
    pub(super) fn is_alive(&self) -> bool {
        match &self.pin {
            #[cfg(target_os = "linux")]
            Pin::PidFd(fd) => matches!(poll_exited(fd, Duration::ZERO), Ok(false)),
            // `Unproven` counts as alive: a process has the ID, and it cannot be shown to
            // be another one. (Reporting it dead would end `wait` with an exit that may not
            // have happened.) It never leads to a signal: see `kill`.
            Pin::StartTime(pinned) => identify(*pinned, running(self.pid)) != Identity::Gone,
        }
    }

    /// See [`super::ProcessHandle::wait`].
    pub(super) fn wait(&self, timeout: Duration) -> io::Result<Option<i32>> {
        match &self.pin {
            #[cfg(target_os = "linux")]
            Pin::PidFd(fd) => {
                use std::os::fd::AsFd;

                if !poll_exited(fd, timeout)? {
                    return Ok(None);
                }
                Ok(Some(exit_code(WaitId::PidFd(fd.as_fd()))))
            }
            Pin::StartTime(_) => {
                let start = Instant::now();
                loop {
                    if !self.is_alive() {
                        return Ok(Some(exit_code(WaitId::Pid(self.pid))));
                    }
                    let left = timeout.saturating_sub(start.elapsed());
                    if left.is_zero() {
                        return Ok(None);
                    }
                    std::thread::sleep(left.min(POLL_INTERVAL));
                }
            }
        }
    }

    /// See [`super::ProcessHandle::kill`].
    pub(super) fn kill(&self) -> io::Result<()> {
        match &self.pin {
            #[cfg(target_os = "linux")]
            Pin::PidFd(fd) => gone_is_ok(rustix::process::pidfd_send_signal(fd, Signal::KILL)),
            // Checked first, so that a process that got the ID later is not signalled. A
            // window of microseconds remains between the check and the signal.
            Pin::StartTime(pinned) => match identify(*pinned, running(self.pid)) {
                Identity::Same => gone_is_ok(kill_process(self.pid, Signal::KILL)),
                Identity::Gone => Ok(()),
                // Fail closed: a process has the ID, and nothing says it is ours.
                Identity::Unproven => Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "the process with this ID cannot be proven to be the pinned one; \
                     refusing to signal a bare process ID",
                )),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_that_address_groups_are_rejected() {
        assert!(pid_of(1).is_ok());
        assert!(pid_of(i32::MAX.cast_unsigned()).is_ok());
        for pid in [0, i32::MAX.cast_unsigned() + 1, u32::MAX] {
            assert_eq!(pid_of(pid).expect_err("rejected").kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn stat_lines_are_parsed_from_the_last_parenthesis() {
        let line = |name: &str, state: &str| {
            format!(
                "4242 ({name}) {state} 1 4242 4242 0 -1 4194304 100 0 0 0 1 2 0 0 20 0 1 0 \
                 987654 1000000 200 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 3 0 0 0 0 0\n"
            )
        };
        let running = Some(Probe::Running((987_654, 0)));
        assert_eq!(parse_stat(line("consoled", "S").as_bytes()), running);
        assert_eq!(parse_stat(line("a b) R (c", "R").as_bytes()), running);
        assert_eq!(parse_stat(line("consoled", "Z").as_bytes()), Some(Probe::Gone));
        assert_eq!(parse_stat(line("consoled", "X").as_bytes()), Some(Probe::Gone));
        assert_eq!(parse_stat(b"4242 (consoled) S 1 2 3"), None);
        assert_eq!(parse_stat(b"no parenthesis"), None);
        assert_eq!(parse_stat(b""), None);
    }

    #[test]
    fn the_process_table_knows_this_process() {
        let pid = pid_of(std::process::id()).expect("own pid");
        let first = running(pid).expect("this process is running");
        assert_eq!(running(pid), Some(first), "the start time does not change");
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(first.is_some(), "the start time is known on Linux and macOS");
    }
}
