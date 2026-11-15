//! Windows: process handles (spec §6.7).
//!
//! A process handle keeps the process object, and with it the process ID, alive: while the
//! handle is open the ID cannot be given to another process, and the exit code stays readable.
//!
//! Two properties of `OpenProcess` shape this code:
//!
//! * it succeeds for a process that has exited when somebody still holds a handle to it, so
//!   "opened" does not mean "running": the process object is signalled once the process ended;
//! * it ignores the two low bits of the ID (IDs are multiples of four), so `pid + 1` opens the
//!   process `pid`. The ID is read back from the handle and compared, so that a wrong ID never
//!   acts on a neighbouring process.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_INVALID_PARAMETER, FILETIME, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, GetProcessId, GetProcessTimes, INFINITE, OpenProcess,
    PROCESS_ACCESS_RIGHTS, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};

use super::KILLED_EXIT_CODE;
use crate::dirs::win::io_error;

/// See [`super::cpu_time`].
pub(super) fn cpu_time() -> io::Result<Duration> {
    let (mut created, mut exited) = (FILETIME::default(), FILETIME::default());
    let (mut kernel, mut user) = (FILETIME::default(), FILETIME::default());
    // SAFETY: the pseudo-handle of the current process is always valid, and the four
    // out-pointers are valid for the call.
    unsafe {
        GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user)
    }
    .map_err(io_error)?;
    // Both are counts of 100-nanosecond intervals.
    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    let total = ticks(kernel).saturating_add(ticks(user));
    Ok(Duration::from_nanos(total.saturating_mul(100)))
}

/// A process handle with the rights to wait, to read the exit code, and to terminate.
pub(super) struct Handle {
    process: OwnedHandle,
}

/// Opens the process object with this ID. `Ok(None)` when no process object has it.
fn open_object(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> io::Result<Option<OwnedHandle>> {
    // SAFETY: no pointers are passed; failure is returned.
    let handle = match unsafe { OpenProcess(access, false, pid) } {
        Ok(handle) => handle,
        // "The parameter is incorrect" is how OpenProcess says that no process has this ID.
        Err(error) if error.code() == ERROR_INVALID_PARAMETER.to_hresult() => return Ok(None),
        Err(error) => return Err(io_error(error)),
    };
    // SAFETY: on success the handle is open and owned by this function.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    // OpenProcess ignores the two low bits of the ID. Refuse a handle to a process whose ID is
    // not the one that was asked for. (Reading the ID needs PROCESS_QUERY_LIMITED_INFORMATION,
    // which every caller in this module requests.)
    // SAFETY: `handle` is an open process handle with query access.
    if unsafe { GetProcessId(raw(&handle)) } != pid {
        return Ok(None);
    }
    Ok(Some(handle))
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

/// Whether the process behind `handle` has ended. Needs `SYNCHRONIZE` access.
fn has_exited(handle: &OwnedHandle) -> io::Result<bool> {
    // SAFETY: `handle` is an open process handle with SYNCHRONIZE access; a zero timeout
    // only reads its state.
    match unsafe { WaitForSingleObject(raw(handle), 0) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

/// See [`super::is_alive`].
pub(super) fn is_alive(pid: u32) -> bool {
    match open_object(pid, PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION) {
        Ok(Some(process)) => matches!(has_exited(&process), Ok(false)),
        Ok(None) => false,
        // The object exists, but belongs to somebody else: it counts as running.
        Err(error) => error.kind() == io::ErrorKind::PermissionDenied,
    }
}

impl Handle {
    /// See [`super::ProcessHandle::open`].
    pub(super) fn open(pid: u32) -> io::Result<Option<Self>> {
        let access = PROCESS_SYNCHRONIZE | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION;
        let Some(process) = open_object(pid, access)? else { return Ok(None) };
        // An object that only lingers because of somebody's handle is not a running process.
        if has_exited(&process)? {
            return Ok(None);
        }
        Ok(Some(Self { process }))
    }

    /// See [`super::ProcessHandle::is_pinned`]: a process handle always pins.
    pub(super) fn is_pinned(&self) -> bool {
        true
    }

    /// The process handle itself, borrowed.
    pub(super) fn as_handle(&self) -> std::os::windows::io::BorrowedHandle<'_> {
        std::os::windows::io::AsHandle::as_handle(&self.process)
    }

    /// See [`super::ProcessHandle::is_alive`].
    pub(super) fn is_alive(&self) -> bool {
        matches!(has_exited(&self.process), Ok(false))
    }

    /// See [`super::ProcessHandle::wait`].
    pub(super) fn wait(&self, timeout: Duration) -> io::Result<Option<i32>> {
        let start = Instant::now();
        loop {
            // Whole milliseconds, rounded up. A timeout beyond what one call can express
            // (49 days) is waited for in pieces.
            let left = timeout.saturating_sub(start.elapsed());
            let milliseconds = u32::try_from(left.as_nanos().div_ceil(1_000_000))
                .map_or(INFINITE - 1, |milliseconds| milliseconds.min(INFINITE - 1));
            // SAFETY: `process` is an open process handle with SYNCHRONIZE access.
            match unsafe { WaitForSingleObject(raw(&self.process), milliseconds) } {
                WAIT_OBJECT_0 => return self.exit_code().map(Some),
                // The system's timer is coarser than the clock: a wait can time out up to one
                // timer tick (15.6 ms) before the time is really over. The clock decides.
                WAIT_TIMEOUT if start.elapsed() >= timeout => return Ok(None),
                WAIT_TIMEOUT => {}
                _ => return Err(io::Error::last_os_error()),
            }
        }
    }

    /// The exit code of the process, which has ended.
    fn exit_code(&self) -> io::Result<i32> {
        let mut code = 0u32;
        // SAFETY: `process` is an open process handle with query access; `code` is a valid
        // out-pointer.
        unsafe { GetExitCodeProcess(raw(&self.process), &mut code) }.map_err(io_error)?;
        // Bit-for-bit, like `std::process::ExitStatus::code`.
        Ok(code.cast_signed())
    }

    /// See [`super::ProcessHandle::kill`].
    pub(super) fn kill(&self) -> io::Result<()> {
        // SAFETY: `process` is an open process handle with PROCESS_TERMINATE access.
        match unsafe { TerminateProcess(raw(&self.process), KILLED_EXIT_CODE.cast_unsigned()) } {
            Ok(()) => Ok(()),
            // Terminating a process that has already ended fails with "access denied".
            Err(_) if matches!(has_exited(&self.process), Ok(true)) => Ok(()),
            Err(error) => Err(io_error(error)),
        }
    }
}
