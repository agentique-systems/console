//! Helpers for the multi-process tests of `instance` and `spawn`.
//!
//! A test binary re-executes itself to play another process. The role is selected by the
//! `CONSOLE_PLATFORM_TEST_ROLE` environment variable, and the entry point is the `helper_entry`
//! test of the binary (`<test exe> --exact helper_entry --nocapture`), which does nothing in a
//! normal test run.
//!
//! Helper processes report to their parent with lines that contain `@@ `; everything else on
//! their standard output (the test harness's own chatter) is ignored.
//!
//! Every helper is owned by a guard that kills it on drop, so nothing keeps running when a test
//! fails. Helpers that are deliberately detached also end by themselves after a bounded time.

#![allow(dead_code)] // each test binary uses a different subset

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

use console_platform::process::ProcessHandle;
use console_protocol::Channel;

/// Selects the role a re-executed test binary plays.
pub const ROLE_ENV: &str = "CONSOLE_PLATFORM_TEST_ROLE";
/// Marks a protocol line in a helper's output.
pub const MARK: &str = "@@ ";
/// The longest a deliberately detached helper stays alive when nobody kills it.
pub const DETACHED_LIFETIME: Duration = Duration::from_secs(45);

/// Arguments that make a libtest binary run only its `helper_entry` test, uncaptured.
pub fn helper_args() -> Vec<OsString> {
    ["--exact", "helper_entry", "--nocapture"].into_iter().map(OsString::from).collect()
}

/// The role of this process, if it is a helper.
pub fn role() -> Option<String> {
    std::env::var(ROLE_ENV).ok()
}

/// A command that runs this test binary as the helper `role`.
pub fn self_command(role: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("current_exe"));
    command.args(helper_args()).env(ROLE_ENV, role);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // A console of its own, but no window flashing on the desktop during tests.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// A channel name no other test or process uses (COMMON.md: unique channel per test).
pub fn unique_channel() -> Channel {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    Channel::new(format!("t-{}-{n}", std::process::id())).expect("valid channel name")
}

/// Kills and reaps a child process on drop.
pub struct ChildGuard(pub Child);

impl ChildGuard {
    /// Waits for the child to exit by itself. `None` on timeout.
    pub fn wait_timeout(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.0.try_wait().expect("try_wait") {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Kills a detached process (one that is not our child) on drop.
///
/// A process ID that was read from a helper's output, or returned a while ago, may belong to
/// another process by the time it is used (COMMON.md: "Never act on a process you did not
/// start"). So the guard does not keep the ID. When it is built, it opens a handle that pins
/// the process, and checks that the pinned process is the program the test started and is
/// not older than the test. Only then may it kill, and only through that handle.
pub struct PidGuard(Option<ProcessHandle>);

/// The granularity of the clock that stamps a process's start time, and nothing more: a
/// process that the test started cannot carry a stamp that is earlier than the test's own
/// reading of the clock by more than this.
///
/// * Windows: the creation time is taken from the system time as of the last timer tick
///   (15.6 ms), while the test reads the precise system time.
/// * Linux: the start time is the boot time, which `/proc/stat` gives in whole seconds, plus
///   clock ticks of 10 ms.
/// * macOS: microseconds.
const CLOCK_GRANULARITY: Duration = Duration::from_millis(if cfg!(windows) {
    16
} else if cfg!(target_os = "linux") {
    1010
} else {
    1
});

/// How long the pinned process may still show the image of a launcher that is about to
/// replace itself with the expected program (`systemd-run --scope` on Linux).
const IMAGE_WAIT: Duration =
    if cfg!(target_os = "linux") { Duration::from_secs(2) } else { Duration::ZERO };

impl PidGuard {
    /// Pins the process `pid` after verifying that it runs `expected` and was started at or
    /// after `not_before`: the time the test recorded just before it started the process (or
    /// the launcher that starts it).
    ///
    /// `Ok` with nothing to guard when no such process is running any more. `Err` with a
    /// message when the process is not verifiably the expected one: it is then left alone,
    /// and the test should fail with the message.
    pub fn pin(pid: u32, expected: &Path, not_before: SystemTime) -> Result<Self, String> {
        let handle = match ProcessHandle::open(pid) {
            Ok(Some(handle)) => handle,
            Ok(None) => return Ok(Self(None)),
            Err(error) => return Err(format!("cannot open process {pid}: {error}")),
        };
        if !handle.is_pinned() {
            return Err(format!("process {pid} cannot be pinned; it is left alone"));
        }
        let deadline = Instant::now() + IMAGE_WAIT;
        loop {
            let identity = identity(&handle);
            // Where the identity cannot be read through the handle itself (Linux, macOS), it
            // was read by ID. It then describes the pinned process only if that process was
            // alive during the read, which the handle can tell.
            if !handle.is_alive() {
                return Ok(Self(None));
            }
            let problem = match identity {
                Some((_, started)) if started + CLOCK_GRANULARITY < not_before => {
                    return Err(format!(
                        "process {pid} was started before this test ({started:?} is earlier \
                         than {not_before:?}); it is not ours and is left alone"
                    ));
                }
                Some((image, _)) if same_file(&image, expected) => return Ok(Self(Some(handle))),
                Some((image, _)) => format!(
                    "process {pid} runs {}, not the expected program {}; it is left alone",
                    image.display(),
                    expected.display()
                ),
                None => format!(
                    "the image and start time of process {pid} cannot be read; it is left alone"
                ),
            };
            if Instant::now() >= deadline {
                return Err(problem);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Whether a process is pinned (and will be killed on drop).
    pub fn is_guarding(&self) -> bool {
        self.0.is_some()
    }
}

impl std::fmt::Debug for PidGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PidGuard").field(&self.0).finish()
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        if let Some(process) = &self.0 {
            let _ = process.kill();
            let _ = process.wait(Duration::from_secs(5));
        }
    }
}

/// Whether two paths name the same existing file.
fn same_file(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// The executable and the start time of the pinned process, read through its handle: the
/// answer is about that process by construction.
#[cfg(windows)]
fn identity(process: &ProcessHandle) -> Option<(PathBuf, SystemTime)> {
    use std::os::windows::io::{AsHandle, AsRawHandle};

    win::identity(windows::Win32::Foundation::HANDLE(process.as_handle().as_raw_handle()))
}

/// The executable and the start time of the process that has the handle's ID right now.
/// Read-only. There is no handle to read these through on Linux (a `pidfd` does not give
/// them), so the caller checks afterwards that the pinned process was alive all the while.
#[cfg(target_os = "linux")]
fn identity(process: &ProcessHandle) -> Option<(PathBuf, SystemTime)> {
    let pid = process.pid();
    let image = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    // `pid (comm) state …`: fields are counted from the last `)`; the start time, in clock
    // ticks since boot, is field 22 (proc(5)).
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let ticks: u64 = stat.rsplit_once(')')?.1.split_ascii_whitespace().nth(19)?.parse().ok()?;
    let boot: u64 = std::fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    // SAFETY: `sysconf` has no preconditions.
    let ticks_per_second = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
    let since_boot = Duration::from_millis(ticks.checked_mul(1000)?.checked_div(ticks_per_second)?);
    Some((image, SystemTime::UNIX_EPOCH + Duration::from_secs(boot) + since_boot))
}

/// The executable and the start time of the process that has the handle's ID right now.
/// Read-only. macOS has no handle to read these through, so the caller checks afterwards
/// that the pinned process was alive all the while.
#[cfg(target_os = "macos")]
fn identity(process: &ProcessHandle) -> Option<(PathBuf, SystemTime)> {
    use std::os::unix::ffi::OsStrExt;

    let pid = libc::c_int::try_from(process.pid()).ok()?;
    let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `path` is writable for the length passed.
    let length = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    let image =
        PathBuf::from(std::ffi::OsStr::from_bytes(path.get(..usize::try_from(length).ok()?)?));
    if image.as_os_str().is_empty() {
        return None;
    }
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is writable for `size` bytes, the size of the structure this flavour
    // fills in.
    let written = unsafe {
        libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size)
    };
    if written != size {
        return None;
    }
    // SAFETY: zero-initialised (valid for a structure of integers and byte arrays) and then
    // filled in completely by the kernel.
    let info = unsafe { info.assume_init() };
    let started =
        Duration::from_secs(info.pbi_start_tvsec) + Duration::from_micros(info.pbi_start_tvusec);
    Some((image, SystemTime::UNIX_EPOCH + started))
}

/// Other POSIX systems: no process table that these helpers know how to read.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn identity(_process: &ProcessHandle) -> Option<(PathBuf, SystemTime)> {
    None
}

/// Polls `condition` until it holds or `timeout` passes.
pub fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The lines of a stream, read on a thread so that the test can wait with a timeout.
pub struct Lines {
    receiver: mpsc::Receiver<String>,
}

impl Lines {
    /// Starts reading `stream` to its end.
    pub fn spawn(stream: impl Read + Send + 'static) -> Self {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self { receiver }
    }

    /// The next protocol line whose text after the mark starts with `kind`, without the mark.
    /// `None` at end of stream or on timeout.
    pub fn next_marked(&self, kind: &str, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self.receiver.recv_timeout(left).ok()?;
            if let Some(text) = marked(&line)
                && text.starts_with(kind)
            {
                return Some(text.to_owned());
            }
        }
    }

    /// Waits for the end of the stream. `false` on timeout: somebody still holds the write end.
    pub fn wait_eof(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            match self.receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => return true,
                Err(RecvTimeoutError::Timeout) => return false,
            }
        }
    }
}

/// The text after the protocol mark, if `line` has one.
pub fn marked(line: &str) -> Option<&str> {
    line.find(MARK).map(|at| line[at + MARK.len()..].trim_end())
}

/// The value of `key=value` in a protocol line.
pub fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_whitespace().find_map(|token| token.strip_prefix(key)?.strip_prefix('='))
}

/// Waits until `file` contains a protocol line that starts with `kind`, and returns it.
pub fn wait_for_marked_line(file: &Path, kind: &str, timeout: Duration) -> Option<String> {
    let mut found = None;
    wait_until(timeout, || {
        let text = std::fs::read(file).map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        found = text
            .unwrap_or_default()
            .lines()
            .filter_map(marked)
            .find(|text| text.starts_with(kind))
            .map(str::to_owned);
        found.is_some()
    });
    found
}

/// Whether a process with this ID is running (`console_platform::process`; subject to PID
/// reuse, so only for processes that the test started moments ago).
pub fn is_alive(pid: u32) -> bool {
    console_platform::process::is_alive(pid)
}

/// Windows process, job, console, and session helpers for the tests.
#[cfg(windows)]
pub mod win {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::PathBuf;
    use std::process::Child;
    use std::time::{Duration, SystemTime};

    use windows::Win32::Foundation::{FILETIME, HANDLE};
    use windows::Win32::System::Console::GetConsoleCP;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_PROCESS_ID_LIST,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicProcessIdList,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    };
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows::core::{BOOL, PCWSTR, PWSTR};

    /// 100-nanosecond intervals between 1601-01-01 (the `FILETIME` epoch) and 1970-01-01.
    const UNIX_EPOCH_AS_FILETIME: u64 = 116_444_736_000_000_000;

    /// A `FILETIME` as a `SystemTime`. `None` for times before 1970.
    pub fn system_time(time: FILETIME) -> Option<SystemTime> {
        let ticks = (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
        let since_unix_epoch = ticks.checked_sub(UNIX_EPOCH_AS_FILETIME)?;
        Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(since_unix_epoch.checked_mul(100)?))
    }

    /// When the process behind `process` was created. Needs query access.
    pub fn creation_time(process: HANDLE) -> Option<SystemTime> {
        let mut times = [FILETIME::default(); 4];
        let [creation, exit, kernel, user] = &mut times;
        // SAFETY: `process` is an open process handle with query access; the four
        // out-pointers are valid and distinct.
        unsafe { GetProcessTimes(process, creation, exit, kernel, user) }.ok()?;
        system_time(times[0])
    }

    /// The executable and the creation time of the process behind `process`, an open
    /// process handle with query access. Nothing is looked up by process ID.
    pub fn identity(process: HANDLE) -> Option<(PathBuf, SystemTime)> {
        let mut path = vec![0u16; 32_768];
        let mut length = path.len() as u32;
        // SAFETY: `path` is writable for `length` characters; `length` is a valid in-out
        // pointer and receives the number of characters written.
        unsafe {
            QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                PWSTR(path.as_mut_ptr()),
                &mut length,
            )
        }
        .ok()?;
        let image = PathBuf::from(std::ffi::OsString::from_wide(path.get(..length as usize)?));
        Some((image, creation_time(process)?))
    }

    /// Opens the process with this ID for queries only: the handle cannot terminate or
    /// change anything.
    fn open(pid: u32) -> Option<OwnedHandle> {
        // SAFETY: no pointers are passed; failure is handled.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
        // SAFETY: on success the handle is open and owned by this function.
        Some(unsafe { OwnedHandle::from_raw_handle(handle.0) })
    }

    /// Whether the process is a member of any job. `None` when it cannot be opened.
    pub fn in_any_job(pid: u32) -> Option<bool> {
        let process = open(pid)?;
        let mut result = BOOL::default();
        // SAFETY: `process` is an open handle with query access; `result` is a valid out-pointer.
        unsafe { IsProcessInJob(HANDLE(process.as_raw_handle()), None, &mut result) }.ok()?;
        Some(result.as_bool())
    }

    /// The limit flags of the current process's immediate job. `None` when it is in no job.
    pub fn current_job_limits() -> Option<u32> {
        let mut in_job = BOOL::default();
        // SAFETY: the pseudo-handle is always valid; `in_job` is a valid out-pointer.
        unsafe { IsProcessInJob(GetCurrentProcess(), None, &mut in_job) }.expect("IsProcessInJob");
        if !in_job.as_bool() {
            return None;
        }
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // SAFETY: a null job handle means "the job of the calling process"; `info` is writable
        // for the size passed.
        unsafe {
            QueryInformationJobObject(
                None,
                JobObjectExtendedLimitInformation,
                (&raw mut info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                None,
            )
        }
        .expect("QueryInformationJobObject");
        Some(info.BasicLimitInformation.LimitFlags.0)
    }

    /// Whether this process is attached to a console.
    pub fn has_console() -> bool {
        // SAFETY: no arguments; returns 0 when the process has no console.
        unsafe { GetConsoleCP() != 0 }
    }

    /// The terminal-services session of a process.
    pub fn session_id(pid: u32) -> u32 {
        let mut session = u32::MAX;
        // SAFETY: `session` is a valid out-pointer.
        unsafe { ProcessIdToSessionId(pid, &mut session) }.expect("ProcessIdToSessionId");
        session
    }

    /// A kill-on-close job object. Dropping it closes the only handle, which terminates every
    /// process in the job: what an IDE, terminal, or test harness does to its children.
    pub struct Job(OwnedHandle);

    impl Job {
        /// Creates a job with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, with or without
        /// `JOB_OBJECT_LIMIT_BREAKAWAY_OK`.
        pub fn new(breakaway_ok: bool) -> Self {
            // SAFETY: default security attributes and no name.
            let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }.expect("CreateJobObjectW");
            // SAFETY: on success the handle is open and owned by this function.
            let job = unsafe { OwnedHandle::from_raw_handle(job.0) };
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if breakaway_ok {
                info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            }
            // SAFETY: `job` is an open job handle; `info` is readable for the size passed.
            unsafe {
                SetInformationJobObject(
                    HANDLE(job.as_raw_handle()),
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            }
            .expect("SetInformationJobObject");
            Self(job)
        }

        /// Puts a running child into the job. If the child is already in jobs, this one is
        /// nested inside them.
        pub fn assign(&self, child: &Child) {
            // SAFETY: both handles are open; the child handle has full access.
            unsafe {
                AssignProcessToJobObject(
                    HANDLE(self.0.as_raw_handle()),
                    HANDLE(child.as_raw_handle()),
                )
            }
            .expect("AssignProcessToJobObject");
        }

        /// The IDs of the processes in the job now, in it directly or in a job nested in it
        /// (at most 64; the tests put one launcher and its console host in a job).
        pub fn process_ids(&self) -> Vec<u32> {
            const CAPACITY: usize = 64;
            // The list: two `u32` counts, then `CAPACITY` IDs of pointer size. `usize`
            // elements give it the alignment of `JOBOBJECT_BASIC_PROCESS_ID_LIST`.
            let mut buffer = vec![0usize; 1 + CAPACITY];
            let list = buffer.as_mut_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
            // SAFETY: `self.0` is an open job handle with all access (this process created
            // the job); `buffer` is writable for the size passed.
            unsafe {
                QueryInformationJobObject(
                    Some(HANDLE(self.0.as_raw_handle())),
                    JobObjectBasicProcessIdList,
                    list.cast(),
                    size_of_val(buffer.as_slice()) as u32,
                    None,
                )
            }
            .expect("QueryInformationJobObject");
            // SAFETY: the call filled in the header and `NumberOfProcessIdsInList` entries,
            // which fit in `buffer` by the size passed; the pointer to them is derived from
            // `buffer`.
            let ids = unsafe {
                let count = (*list).NumberOfProcessIdsInList as usize;
                std::slice::from_raw_parts(
                    (&raw const (*list).ProcessIdList).cast::<usize>(),
                    count,
                )
            };
            ids.iter().map(|&id| id as u32).collect()
        }
    }

    /// Whether the process with this ID runs `program`. Read-only: the process is opened for
    /// queries, its image read through that handle. `false` when it has exited.
    pub fn runs(pid: u32, program: &std::path::Path) -> bool {
        open(pid)
            .and_then(|process| identity(HANDLE(process.as_raw_handle())))
            .is_some_and(|(image, _)| super::same_file(&image, program))
    }
}
