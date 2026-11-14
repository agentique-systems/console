//! Process queries by PID: alive, kill, wait (spec §6.7 "Start and discovery", §11.1 rule 4).
//!
//! The daemon is started detached ([`crate::spawn`]), so whoever started it holds nothing but
//! a process ID. This module is the one place that turns a PID into answers, so that the
//! daemon harness and the tests need no OS-specific code.
//!
//! # PID reuse
//!
//! A process ID names a process only while that process exists. Afterwards the OS may give the
//! same number to an unrelated process.
//!
//! * [`is_alive`] and [`kill`] take a bare PID and are **subject to reuse**: they act on
//!   whatever process has that ID at the moment of the call. Use them only when something else
//!   keeps the ID from being reused (an open [`std::process::Child`], a [`ProcessHandle`]) or
//!   in a window short enough for the risk to be acceptable.
//! * [`ProcessHandle`] pins one process. On Windows it is a process handle: the ID cannot be
//!   reused while the handle is open. On Linux it is a `pidfd` (kernel 5.3 or later), which
//!   keeps referring to the same process forever. On macOS, and on Linux without `pidfd`, it
//!   is the PID together with the process's start time: every call first checks that the
//!   process with that ID still has that start time, which leaves a window of microseconds
//!   between the check and the action.
//!
//! # What "alive" means
//!
//! A process is alive from its creation until it exits. A process that has exited but whose
//! exit status has not been collected (a zombie on Linux and macOS; on Windows, a process
//! object kept by an open handle) is **not** alive.
//!
//! # Scope
//!
//! [`kill`] ends exactly one process: never its children, its job, or its process group.
//! Process trees belong to the PTY adapter.

use std::fmt;
use std::io;
use std::time::Duration;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
mod win;
#[cfg(windows)]
use win as imp;

/// The exit code [`ProcessHandle::wait`] reports when the process has ended but the OS does
/// not tell this process how. Only Linux and macOS produce it, and only for a process that is
/// not a child of the caller: there, exit statuses are visible to the parent alone.
pub const EXIT_CODE_UNKNOWN: i32 = i32::MIN;

/// The exit code of a process ended by [`kill`] or [`ProcessHandle::kill`] on Windows. On Linux
/// and macOS such a process ends by `SIGKILL` and [`ProcessHandle::wait`] reports `-9`.
pub const KILLED_EXIT_CODE: i32 = 1;

/// Checks that `pid` can name a single process on every platform.
///
/// Zero is the idle process on Windows and "the caller's process group" for POSIX `kill`;
/// values above `i32::MAX` are negative as a POSIX `pid_t`, which `kill` reads as "a process
/// group" or "every process". None of them may ever reach the OS.
fn validate(pid: u32) -> io::Result<u32> {
    if pid == 0 || i32::try_from(pid).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{pid} is not the ID of a single process"),
        ));
    }
    Ok(pid)
}

/// Whether a process with this ID is running right now (spec §6.7).
///
/// Subject to PID reuse: see the [module documentation](self). `false` for zero and for values
/// above `i32::MAX`, which name no single process. A process that exists but that the caller
/// may not query counts as running.
#[must_use]
pub fn is_alive(pid: u32) -> bool {
    validate(pid).is_ok_and(imp::is_alive)
}

/// Ends the process with this ID, and only that process (spec §6.7).
///
/// The process gets no chance to clean up: `TerminateProcess` with exit code
/// [`KILLED_EXIT_CODE`] on Windows, `SIGKILL` elsewhere. The call returns once the request is
/// made; use [`ProcessHandle::wait`] to learn when the process is gone.
///
/// Subject to PID reuse: see the [module documentation](self).
///
/// # Errors
///
/// * [`io::ErrorKind::InvalidInput`] for zero and for values above `i32::MAX`. Nothing is
///   signalled.
/// * [`io::ErrorKind::PermissionDenied`] when the process belongs to somebody else.
///
/// A process that has already exited, or an ID that names no process, is `Ok`.
pub fn kill(pid: u32) -> io::Result<()> {
    imp::kill(validate(pid)?)
}

/// One pinned process (spec §6.7): the answers keep referring to the process that had the ID
/// when the handle was opened, even after that process has exited and its ID has been given
/// to another one. See the [module documentation](self) for how each platform pins.
pub struct ProcessHandle {
    inner: imp::Handle,
    pid: u32,
}

impl ProcessHandle {
    /// Pins the running process with this ID. `Ok(None)` when no such process is running.
    ///
    /// The lookup itself is subject to PID reuse: open the handle while something else still
    /// guarantees which process the ID names (for example right after [`crate::spawn`]
    /// returned it).
    ///
    /// # Errors
    ///
    /// * [`io::ErrorKind::InvalidInput`] for zero and for values above `i32::MAX`.
    /// * [`io::ErrorKind::PermissionDenied`] when the process belongs to somebody else
    ///   (Windows; elsewhere the handle opens and [`kill`](Self::kill) fails).
    pub fn open(pid: u32) -> io::Result<Option<ProcessHandle>> {
        let pid = validate(pid)?;
        Ok(imp::Handle::open(pid)?.map(|inner| ProcessHandle { inner, pid }))
    }

    /// The ID the process had when the handle was opened. Once the process has exited, the
    /// number may belong to another process.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Whether the pinned process is still running. Never `true` for another process that got
    /// the same ID later.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.inner.is_alive()
    }

    /// Waits up to `timeout` for the pinned process to exit. `Ok(None)` on timeout; the
    /// process is left running.
    ///
    /// On exit, `Ok(Some(code))`:
    ///
    /// * **Windows:** the exit code, also for processes that are not children of the caller,
    ///   and for as long as the handle is held. Codes above `i32::MAX` (`NTSTATUS` values such
    ///   as `0xC000013A`) appear as negative numbers, like [`std::process::ExitStatus::code`].
    /// * **Linux and macOS, child of the caller:** the exit status (0–255), or the negated
    ///   signal number when a signal ended it (`-9` after [`kill`](Self::kill)). The status is
    ///   read without collecting it, so a [`std::process::Child`] for the same process still
    ///   works; it is available until the child is reaped.
    /// * **Linux and macOS, any other process:** [`EXIT_CODE_UNKNOWN`].
    ///
    /// On Linux with a `pidfd` and on Windows the wait blocks in the kernel; otherwise it
    /// polls every 10 ms.
    pub fn wait(&self, timeout: Duration) -> io::Result<Option<i32>> {
        self.inner.wait(timeout)
    }

    /// Ends the pinned process, and only that process. `Ok` when it has already exited. Like
    /// [`kill`], it does not wait for the process to be gone.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::PermissionDenied`] when the process belongs to somebody else.
    pub fn kill(&self) -> io::Result<()> {
        self.inner.kill()
    }
}

impl fmt::Debug for ProcessHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessHandle").field("pid", &self.pid).finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ids_of_single_processes_are_valid() {
        for pid in [1, 4, std::process::id(), i32::MAX.cast_unsigned()] {
            assert_eq!(validate(pid).ok(), Some(pid));
        }
        for pid in [0, i32::MAX.cast_unsigned() + 1, u32::MAX - 1, u32::MAX] {
            let error = validate(pid).expect_err("must be rejected");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{pid}");
        }
    }

    /// The public functions reject before they reach the OS: the platform functions are never
    /// called with an ID that POSIX `kill` would read as a group or as "everything".
    #[test]
    fn invalid_ids_never_reach_the_os() {
        for pid in [0, i32::MAX.cast_unsigned() + 1, u32::MAX] {
            assert!(!is_alive(pid), "{pid}");
            assert_eq!(kill(pid).expect_err("kill").kind(), io::ErrorKind::InvalidInput);
            let error = ProcessHandle::open(pid).expect_err("open");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn handles_can_be_shared_between_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ProcessHandle>();
    }

    #[test]
    fn the_current_process_is_alive() {
        let pid = std::process::id();
        assert!(is_alive(pid));
        let handle = ProcessHandle::open(pid).expect("open").expect("this process exists");
        assert_eq!(handle.pid(), pid);
        assert!(handle.is_alive());
        assert_eq!(handle.wait(Duration::ZERO).expect("wait"), None);
        assert_eq!(handle.wait(Duration::from_millis(30)).expect("wait"), None);
        assert!(format!("{handle:?}").contains(&pid.to_string()));
    }
}
