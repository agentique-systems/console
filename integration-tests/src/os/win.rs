//! Windows: identity of a pinned process, kill-on-close job objects, and statistics.

use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

use anyhow::{Context, ensure};
use console_platform::process::ProcessHandle;
use windows::Win32::Foundation::{FILETIME, HANDLE, NTSTATUS};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT,
    JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows::Win32::System::Threading::{
    GetProcessHandleCount, GetProcessTimes, PROCESS_NAME_WIN32, QueryFullProcessImageNameW,
    THREAD_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::WindowsProgramming::QueryProcessCycleTime;
use windows::core::{BOOL, PCWSTR, PWSTR};

use super::{OsError, ProcStats};

/// Whether [`prove_identity`] can prove a process's identity on this platform.
pub const HAS_PROCESS_HANDLES: bool = true;

/// Whether [`hang_up_and_kill_group`] works on this platform.
pub const HAS_PROCESS_GROUPS: bool = false;

/// `CREATE_NO_WINDOW`: a console of its own that never shows a window.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A point in time on the clock the kernel stamps process creation with: the system time as
/// it advances with the clock interrupt, in 100 ns units since 1601.
///
/// `std::time::SystemTime::now` reads the *precise* system time, which runs up to one clock
/// tick ahead of this one. A process created just after a precise reading could therefore
/// carry an earlier creation time. Both sides of the comparison in [`prove_identity`] use the
/// same clock instead, so the check needs no tolerance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Stamp(u64);

fn filetime(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

impl Stamp {
    /// Now.
    #[must_use]
    pub fn now() -> Stamp {
        // SAFETY: the function takes no arguments and cannot fail.
        Stamp(filetime(unsafe { GetSystemTimeAsFileTime() }))
    }
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

/// The process handle inside a pinned process, valid while `process` is borrowed.
fn pinned(process: &ProcessHandle) -> HANDLE {
    HANDLE(process.as_handle().as_raw_handle())
}

/// The creation time of the process behind `process`.
fn creation_time(process: HANDLE) -> anyhow::Result<u64> {
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    // SAFETY: `process` is an open process handle with query access; the four out-pointers
    // are valid for writes.
    unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }
        .context("GetProcessTimes")?;
    Ok(filetime(created))
}

/// The Win32 path of the executable image of the process behind `process`.
fn image_path(process: HANDLE) -> anyhow::Result<PathBuf> {
    let mut buffer = vec![0u16; 32_768];
    let mut len = buffer.len() as u32;
    // SAFETY: `process` is an open process handle with query access; `buffer` is writable for
    // `len` UTF-16 units, and `len` is a valid in/out pointer.
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        )
    }
    .context("QueryFullProcessImageNameW")?;
    Ok(PathBuf::from(String::from_utf16(&buffer[..len as usize]).context("image path")?))
}

/// Proves that a pinned process is the one the caller means, **through the pinned handle**:
/// its executable image must be exactly `image`, and it must not have been created before
/// `not_before`, a moment the caller recorded before it caused the process to be started.
///
/// The handle was opened first (`ProcessHandle::open`), so the process ID cannot be reused
/// while the questions are asked, and both answers are about the pinned process by
/// construction. Nothing is done to the process here; a caller that gets an error must not
/// act on the process either.
pub fn prove_identity(
    process: &ProcessHandle,
    image: &Path,
    not_before: Stamp,
) -> anyhow::Result<()> {
    let pid = process.pid();
    let actual = image_path(pinned(process))?;
    let same = std::fs::canonicalize(&actual).with_context(|| actual.display().to_string())?
        == std::fs::canonicalize(image).with_context(|| image.display().to_string())?;
    ensure!(
        same,
        "process {pid} runs {}, not {}: it is not the process this test started",
        actual.display(),
        image.display()
    );
    let created = creation_time(pinned(process))?;
    ensure!(
        created >= not_before.0,
        "process {pid} was created {} ms before this test could have started it: it is not \
         the process this test started",
        (not_before.0 - created) / 10_000
    );
    Ok(())
}

/// Whether a pinned process is a member of any job object.
pub fn in_any_job(process: &ProcessHandle) -> anyhow::Result<bool> {
    let mut result = BOOL::default();
    // SAFETY: the handle is open with query access while `process` is borrowed; `result` is a
    // valid out-pointer. No job handle means "any job".
    unsafe { IsProcessInJob(pinned(process), None, &mut result) }.context("IsProcessInJob")?;
    Ok(result.as_bool())
}

/// The resource use of a child process, read through the handle `std` got when it spawned it.
#[must_use]
pub fn child_stats(child: &Child) -> ProcStats {
    stats_of(HANDLE(child.as_raw_handle()))
}

windows::core::link!("ntdll.dll" "system" fn NtGetNextThread(
    process : HANDLE, thread : HANDLE, desired_access : u32, handle_attributes : u32,
    flags : u32, new_thread : *mut HANDLE) -> NTSTATUS);

/// `STATUS_NO_MORE_ENTRIES`: the enumeration is complete.
const STATUS_NO_MORE_ENTRIES: NTSTATUS = NTSTATUS(0x8000_001A_u32.cast_signed());

/// Counts the threads of a process through its handle.
///
/// `NtGetNextThread` enumerates the threads of *one* process, given a handle to it with
/// `PROCESS_QUERY_INFORMATION` access (the handle of a child has it). The documented
/// alternatives (a Toolhelp snapshot, `NtQuerySystemInformation`) list every thread of every
/// process on the machine, which this harness does not do. The `windows` crate has no binding
/// for the function, hence the declaration above.
fn thread_count(process: HANDLE) -> Option<u32> {
    let mut count = 0u32;
    let mut previous: Option<OwnedHandle> = None;
    loop {
        let after = previous.as_ref().map_or(HANDLE::default(), raw);
        let mut next = HANDLE::default();
        // SAFETY: `process` is an open process handle. The call requires the
        // `PROCESS_QUERY_INFORMATION` access right on it (the limited query right is not
        // enough); a handle without that right makes the call fail with an error status,
        // which is handled below, and has no other effect. `after` is null or an open thread
        // handle of that process returned by the previous call; `next` is a valid out-pointer.
        let status = unsafe {
            NtGetNextThread(process, after, THREAD_QUERY_LIMITED_INFORMATION.0, 0, 0, &mut next)
        };
        if status == STATUS_NO_MORE_ENTRIES {
            return Some(count);
        }
        if status.is_err() || next.is_invalid() || count == u32::MAX {
            return None;
        }
        count += 1;
        // SAFETY: on success `next` is an open thread handle owned by this function. Assigning
        // drops, and thereby closes, the previous one.
        previous = Some(unsafe { OwnedHandle::from_raw_handle(next.0) });
    }
}

fn stats_of(process: HANDLE) -> ProcStats {
    let mut stats = ProcStats::default();

    let mut handles = 0u32;
    // SAFETY: `process` is an open process handle with query access; `handles` is a valid
    // out-pointer.
    if unsafe { GetProcessHandleCount(process, &mut handles) }.is_ok() {
        stats.handles = Some(handles);
    }

    let mut memory = PROCESS_MEMORY_COUNTERS::default();
    let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: `process` is an open process handle with query access; `memory` is writable for
    // `size` bytes.
    if unsafe { K32GetProcessMemoryInfo(process, &mut memory, size) }.as_bool() {
        stats.working_set = Some(memory.WorkingSetSize as u64);
    }

    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    // SAFETY: `process` is an open process handle with query access; the four out-pointers
    // are valid for writes.
    if unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }
        .is_ok()
    {
        let ticks = filetime(kernel) + filetime(user);
        stats.cpu_time = Some(Duration::from_nanos(ticks.saturating_mul(100)));
    }

    let mut cycles = 0u64;
    // SAFETY: `process` is an open process handle with query access; `cycles` is a valid
    // out-pointer.
    if unsafe { QueryProcessCycleTime(process, &mut cycles) }.is_ok() {
        stats.cycles = Some(cycles);
    }

    stats.threads = thread_count(process);
    stats
}

/// Keeps a child process from ever showing a console window (COMMON.md: never open a
/// window). It gets a console of its own, so it shares no console with the test either, and
/// no console control event that reaches the test's console reaches it.
pub fn quiet(command: &mut Command) {
    command.creation_flags(CREATE_NO_WINDOW);
}

/// Process groups are a POSIX facility; nothing to do here.
pub fn own_group(_command: &mut Command) {}

/// Process groups and SIGHUP are POSIX facilities.
pub fn hang_up_and_kill_group(_child: &Child) -> Result<(), OsError> {
    Err(OsError::Unsupported("process groups and SIGHUP are POSIX facilities"))
}

/// A job object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, created and owned by the test: what an
/// IDE, a terminal, or a test harness wraps its children in (spec §6.8, §20 "Daemon killed by
/// launcher job teardown on Windows"). With or without breakaway.
///
/// Closing it ([`Job::close`], or dropping it) terminates every process in it. Only processes
/// the test itself assigned, and their descendants, are ever in it.
#[derive(Debug)]
pub struct Job(OwnedHandle);

impl Job {
    /// Creates an empty, unnamed job that kills its processes when its last handle closes, and
    /// that forbids breakaway.
    pub fn kill_on_close() -> Result<Job, OsError> {
        Self::create(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)
    }

    /// Like [`Job::kill_on_close`], and a process in it may be created outside it
    /// (`JOB_OBJECT_LIMIT_BREAKAWAY_OK`): the job of a launcher that lets `consoled` break
    /// away (spec §6.8 `CREATE_BREAKAWAY_FROM_JOB`).
    pub fn kill_on_close_with_breakaway() -> Result<Job, OsError> {
        Self::create(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK)
    }

    fn create(flags: JOB_OBJECT_LIMIT) -> Result<Job, OsError> {
        let failed =
            |what: &str, error: windows::core::Error| OsError::Failed(format!("{what}: {error}"));
        // SAFETY: default security attributes and no name.
        let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }
            .map_err(|error| failed("CreateJobObjectW", error))?;
        // SAFETY: on success the handle is open and owned by this function alone. Nothing else
        // can open an unnamed job, so this is its only handle.
        let job = unsafe { OwnedHandle::from_raw_handle(job.0) };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = flags;
        // SAFETY: `job` is an open job handle; `info` is readable for the size passed.
        unsafe {
            SetInformationJobObject(
                raw(&job),
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        }
        .map_err(|error| failed("SetInformationJobObject", error))?;
        Ok(Job(job))
    }

    /// Puts a child of the test into the job. A child that is already in jobs (cargo's and
    /// nextest's, or another [`Job`]) gets this one nested inside them, where the system
    /// allows it.
    pub fn assign(&self, child: &Child) -> anyhow::Result<()> {
        // SAFETY: both handles are open; the child handle `std` holds has full access.
        unsafe { AssignProcessToJobObject(raw(&self.0), HANDLE(child.as_raw_handle())) }
            .context("AssignProcessToJobObject")
    }

    fn has(&self, process: HANDLE) -> anyhow::Result<bool> {
        let mut result = BOOL::default();
        // SAFETY: both handles are open, the process handle with query access; `result` is a
        // valid out-pointer.
        unsafe { IsProcessInJob(process, Some(raw(&self.0)), &mut result) }
            .context("IsProcessInJob")?;
        Ok(result.as_bool())
    }

    /// Whether a child of the test is in this job.
    pub fn contains_child(&self, child: &Child) -> anyhow::Result<bool> {
        self.has(HANDLE(child.as_raw_handle()))
    }

    /// Whether a pinned process is in this job.
    pub fn contains(&self, process: &ProcessHandle) -> anyhow::Result<bool> {
        self.has(pinned(process))
    }

    /// Closes the job's only handle: every process in it is terminated.
    pub fn close(self) {
        drop(self);
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::System::Threading::GetCurrentProcess;

    use super::*;

    fn own_process() -> ProcessHandle {
        ProcessHandle::open(std::process::id()).unwrap().expect("this process is running")
    }

    #[test]
    fn a_process_that_predates_the_recorded_moment_is_refused() {
        // This test process was created before "now".
        let own = std::env::current_exe().unwrap();
        let error = prove_identity(&own_process(), &own, Stamp::now()).unwrap_err();
        assert!(error.to_string().contains("before this test could have started it"), "{error}");
    }

    #[test]
    fn a_process_with_another_image_is_refused() {
        let other = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap().join("explorer.exe");
        let error = prove_identity(&own_process(), &other, Stamp(0)).unwrap_err();
        assert!(error.to_string().contains("it is not the process this test started"), "{error}");
    }

    #[test]
    fn the_right_image_and_a_later_creation_are_accepted() {
        let own = std::env::current_exe().unwrap();
        prove_identity(&own_process(), &own, Stamp(0)).unwrap();
        // Whether this test process is in a job depends on who runs it; the call must work.
        in_any_job(&own_process()).unwrap();
    }

    #[test]
    fn statistics_are_read_through_a_handle() {
        // SAFETY: the pseudo-handle of the current process is always valid.
        let own = unsafe { GetCurrentProcess() };
        let stats = stats_of(own);
        assert!(stats.handles.unwrap() > 0, "{stats}");
        assert!(stats.working_set.unwrap() > 0, "{stats}");
        assert!(stats.cycles.unwrap() > 0, "{stats}");
        assert!(stats.cpu_time.is_some(), "{stats}");

        // The thread count follows a thread that is started.
        let before = stats.threads.expect("thread count");
        assert!(before >= 1);
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (ready, started) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            ready.send(()).unwrap();
            let _ = wait.recv();
        });
        started.recv().unwrap();
        assert!(stats_of(own).threads.unwrap() > before);
        drop(release);
        thread.join().unwrap();
    }

    #[test]
    fn a_stamp_never_runs_ahead_of_a_later_one() {
        let first = Stamp::now();
        assert!(Stamp::now() >= first);
    }
}
