//! Process queries by PID: alive, wait, kill (spec §6.7 "Start and discovery", §11.1 rule 4).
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
//! * [`is_alive`] takes a bare PID and is **subject to reuse**: it answers for whatever
//!   process has that ID at the moment of the call. It only reads. There is deliberately no
//!   function that kills by bare PID: a process can only be ended through a
//!   [`ProcessHandle`], that is, after it has been pinned.
//! * [`ProcessHandle`] pins one process. On Windows it is a process handle: the ID cannot be
//!   reused while the handle is open. On Linux it is a `pidfd` (kernel 5.3 or later), which
//!   keeps referring to the same process forever. On macOS, and on Linux without `pidfd`, it
//!   is the PID together with the process's start time. `kill` signals only after it has read
//!   the process table and found **that start time** for the ID, which leaves a window of
//!   microseconds between the check and the signal. If the table cannot be read at that
//!   moment, identity is not proven and nothing is signalled
//!   ([`io::ErrorKind::Unsupported`]); `is_alive` and `wait` then go by what is proven, namely
//!   that some process has the ID.
//! * **An unpinned handle.** Where neither a `pidfd` nor a start time can be had, the handle
//!   holds nothing but the PID ([`ProcessHandle::is_pinned`] is `false`). That is the case on
//!   Linux when `pidfd_open` is unavailable (a kernel before 5.3, or a sandbox that filters
//!   the call) **and** `/proc` is not mounted or hides the process; on macOS when the process
//!   belongs to another user; and always on other POSIX systems. Its `is_alive` and `wait`
//!   are then as subject to reuse as [`is_alive`], and its `kill` never signals: it is `Ok`
//!   when no process has the ID any more, and [`io::ErrorKind::Unsupported`] otherwise. Never
//!   the case on Windows.
//!
//! # What "alive" means
//!
//! A process is alive from its creation until it exits. A process that has exited but whose
//! exit status has not been collected (a zombie on Linux and macOS; on Windows, a process
//! object kept by an open handle) is **not** alive.
//!
//! # Scope
//!
//! [`ProcessHandle::kill`] ends exactly one process: never its children, its job, or its
//! process group. Process trees belong to the PTY adapter.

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

/// The exit code of a process ended by [`ProcessHandle::kill`] on Windows: `0xE04B494C`, the
/// value `console-pty` gives the sessions it kills. No program returns it by accident, so a
/// kill is never mistaken for an ordinary failure (exit code 1), nor the other way round. As
/// an `i32` it is negative, like every code above `i32::MAX` (see [`ProcessHandle::wait`]).
///
/// On Linux and macOS a killed process ends by `SIGKILL`, and [`ProcessHandle::wait`] reports
/// `-9` for a child of the caller.
pub const KILLED_EXIT_CODE: i32 = 0xE04B_494C_u32.cast_signed();

// The value of `console_pty::conpty::KILL_EXIT_CODE` (crates/console-pty/src/conpty/session.rs).
// This crate cannot depend on `console-pty`, so the number is written out here as well; whoever
// changes one of the two constants must change the other. The build fails if this one drifts.
const _: () = assert!(KILLED_EXIT_CODE.cast_unsigned() == 0xE04B_494C);

/// When a process started, in the units of the platform's process table. Only compared for
/// equality: together with the PID it identifies one process.
#[cfg(any(unix, test))]
type StartTime = (u64, u64);

/// What one look at the process table proves about the process a handle was opened for, when
/// the handle pins by start time (Linux without `pidfd`, macOS).
#[cfg(any(unix, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Identity {
    /// A process with the ID is running and has the pinned start time: it is the one.
    Same,
    /// No process with the ID is running, or one with another start time: the pinned
    /// process has ended.
    Gone,
    /// A process with the ID is running, and whether it is the pinned one cannot be told:
    /// the handle has no start time, or the table gave none this time.
    Unproven,
}

/// Decides [`Identity`]. `pinned` is the start time the handle recorded, if it could; `seen`
/// is the look at the table: `None` when no running process has the ID, `Some(None)` when
/// one has but its start time cannot be read, `Some(Some(_))` with the start time otherwise.
///
/// Only [`Identity::Same`] permits a signal. Everything else fails closed.
#[cfg(any(unix, test))]
fn identify(pinned: Option<StartTime>, seen: Option<Option<StartTime>>) -> Identity {
    match (pinned, seen) {
        (_, None) => Identity::Gone,
        (Some(pinned), Some(Some(now))) if pinned == now => Identity::Same,
        (Some(_), Some(Some(_))) => Identity::Gone,
        (Some(_), Some(None)) | (None, Some(_)) => Identity::Unproven,
    }
}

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

/// The processor time the calling process has used since it started, on all its threads
/// together, in user and kernel mode (spec §2.4 M-07: an idle session costs nothing, which
/// a test can only show by measuring).
///
/// * **Windows:** `GetProcessTimes`, kernel plus user time. The system accounts in clock
///   ticks (15.6 ms by default), so short bursts can read as zero.
/// * **Linux, macOS:** `clock_gettime(CLOCK_PROCESS_CPUTIME_ID)`.
///
/// The value never decreases. Take two readings and subtract.
pub fn cpu_time() -> io::Result<Duration> {
    imp::cpu_time()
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

    /// Whether the handle really pins its process. Always `true` on Windows. `false` for the
    /// unpinned handle that the [module documentation](self) describes: the answers of such
    /// a handle are subject to PID reuse, and it does not kill.
    #[must_use]
    pub fn is_pinned(&self) -> bool {
        self.inner.is_pinned()
    }

    /// The ID the process had when the handle was opened. Once the process has exited, the
    /// number may belong to another process.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Whether the pinned process is still running.
    ///
    /// On Windows and with a `pidfd` this is never `true` for another process that got the
    /// same ID later. A handle that pins by start time says `false` as soon as the ID is free
    /// or has another start time, and `true` while some process has the ID and its start
    /// time matches **or cannot be read** at the moment: existence is all that is proven
    /// then. An unpinned handle answers like the bare [`is_alive`].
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

    /// Ends the pinned process, and only that process. `Ok` when it has already exited.
    ///
    /// The process gets no chance to clean up: `TerminateProcess` with exit code
    /// [`KILLED_EXIT_CODE`] on Windows, `SIGKILL` elsewhere. The call returns once the request
    /// is made; use [`wait`](Self::wait) to learn when the process is gone.
    ///
    /// # Errors
    ///
    /// * [`io::ErrorKind::PermissionDenied`] when the process belongs to somebody else.
    /// * [`io::ErrorKind::Unsupported`] when a process has the ID but it cannot be proven to
    ///   be the pinned one: the handle is not pinned ([`is_pinned`](Self::is_pinned)), or it
    ///   pins by start time and the process table cannot be read right now. Nothing is
    ///   signalled, because the ID may belong to another process.
    pub fn kill(&self) -> io::Result<()> {
        self.inner.kill()
    }
}

/// The process handle behind a [`ProcessHandle`], for queries that this module does not
/// offer (image path, creation time). It has the rights `SYNCHRONIZE`, `PROCESS_TERMINATE`,
/// and `PROCESS_QUERY_LIMITED_INFORMATION`. A query through it is about the pinned process by
/// construction, which a second lookup by process ID is not.
#[cfg(windows)]
impl std::os::windows::io::AsHandle for ProcessHandle {
    fn as_handle(&self) -> std::os::windows::io::BorrowedHandle<'_> {
        self.inner.as_handle()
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
            let error = ProcessHandle::open(pid).expect_err("open");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    /// The same value as `console_pty::conpty::KILL_EXIT_CODE`, and not a code that programs
    /// return.
    #[test]
    fn the_exit_code_of_a_kill_is_distinctive() {
        assert_eq!(KILLED_EXIT_CODE.cast_unsigned(), 0xE04B_494C);
        assert!(!(0..=255).contains(&KILLED_EXIT_CODE));
        assert_ne!(KILLED_EXIT_CODE, EXIT_CODE_UNKNOWN);
    }

    /// The decision behind `kill`, `is_alive`, and `wait` of a handle that pins by start
    /// time, with fabricated looks at the process table. Only a positive match of the start
    /// time may lead to a signal.
    #[test]
    fn only_a_matching_start_time_proves_identity() {
        let (pinned, other) = ((987_654, 0), (987_655, 0));
        // The ID is free: the process has ended, whatever the handle knows.
        assert_eq!(identify(Some(pinned), None), Identity::Gone);
        assert_eq!(identify(None, None), Identity::Gone);
        // The same start time: the one and only case that permits a signal.
        assert_eq!(identify(Some(pinned), Some(Some(pinned))), Identity::Same);
        // Another start time: the ID was given to another process.
        assert_eq!(identify(Some(pinned), Some(Some(other))), Identity::Gone);
        // A process has the ID, but the table gives no start time now (the probe's
        // `Unknown`): not proven, although the handle was pinned.
        assert_eq!(identify(Some(pinned), Some(None)), Identity::Unproven);
        // The handle never had a start time: nothing can ever be proven.
        assert_eq!(identify(None, Some(None)), Identity::Unproven);
        assert_eq!(identify(None, Some(Some(pinned))), Identity::Unproven);

        // Exhaustively: `Same` needs a pinned start time and an equal one in the table.
        let times = [None, Some(pinned), Some(other)];
        let looks = [None, Some(None), Some(Some(pinned)), Some(Some(other))];
        for handle in times {
            for look in looks {
                let proven = handle.is_some() && look == Some(handle);
                assert_eq!(identify(handle, look) == Identity::Same, proven, "{handle:?} {look:?}");
            }
        }
    }

    /// Processor time grows when the process computes and stands still while it sleeps.
    #[test]
    fn cpu_time_counts_work_and_not_waiting() {
        let start = cpu_time().expect("readable");
        // Bounded work: a fixed number of steps, far more than one clock tick's worth.
        let mut sum = 0u64;
        let mut steps = 0u64;
        while cpu_time().expect("readable") - start < Duration::from_millis(50) {
            for value in 0..200_000u64 {
                sum = sum.wrapping_mul(31).wrapping_add(std::hint::black_box(value));
            }
            steps += 1;
            assert!(steps < 20_000, "the clock does not advance");
        }
        std::hint::black_box(sum);
        let worked = cpu_time().expect("readable");
        assert!(worked - start >= Duration::from_millis(50));
        assert!(worked >= start, "monotonic");
        // The whole process is measured, and other tests of this binary may run on other
        // threads; so only the reading itself is checked here, not that sleeping is free.
        std::thread::sleep(Duration::from_millis(20));
        assert!(cpu_time().expect("readable") >= worked);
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
        assert!(handle.is_pinned(), "Windows, Linux, and macOS can pin a process of this user");
        assert_eq!(handle.wait(Duration::ZERO).expect("wait"), None);
        assert_eq!(handle.wait(Duration::from_millis(30)).expect("wait"), None);
        assert!(format!("{handle:?}").contains(&pid.to_string()));
    }
}
