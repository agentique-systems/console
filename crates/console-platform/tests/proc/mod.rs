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
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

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

/// Kills a process that is not our child on drop.
pub struct PidGuard(pub u32);

impl Drop for PidGuard {
    fn drop(&mut self) {
        kill_pid(self.0);
    }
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

/// Whether a process with this ID is running.
#[cfg(unix)]
pub fn is_alive(pid: u32) -> bool {
    let pid = rustix::process::Pid::from_raw(pid.cast_signed()).expect("non-zero pid");
    rustix::process::test_kill_process(pid).is_ok()
}

/// Kills the process with this ID, if it exists.
#[cfg(unix)]
pub fn kill_pid(pid: u32) {
    if let Some(pid) = rustix::process::Pid::from_raw(pid.cast_signed()) {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
    }
}

#[cfg(windows)]
#[allow(unused_imports)] // each test binary uses a different subset
pub use win::{is_alive, kill_pid};

/// Windows process, job, console, and session helpers for the tests.
#[cfg(windows)]
pub mod win {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::process::Child;

    use windows::Win32::Foundation::{HANDLE, WAIT_TIMEOUT};
    use windows::Win32::System::Console::GetConsoleCP;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    };
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    };
    use windows::core::{BOOL, PCWSTR};

    fn open(pid: u32) -> Option<OwnedHandle> {
        let access = PROCESS_SYNCHRONIZE | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION;
        // SAFETY: no pointers are passed; failure is handled.
        let handle = unsafe { OpenProcess(access, false, pid) }.ok()?;
        // SAFETY: on success the handle is open and owned by this function.
        Some(unsafe { OwnedHandle::from_raw_handle(handle.0) })
    }

    /// Whether a process with this ID is running.
    pub fn is_alive(pid: u32) -> bool {
        open(pid).is_some_and(|process| {
            // SAFETY: `process` is an open handle with SYNCHRONIZE access.
            unsafe { WaitForSingleObject(HANDLE(process.as_raw_handle()), 0) == WAIT_TIMEOUT }
        })
    }

    /// Kills the process with this ID, if it exists.
    pub fn kill_pid(pid: u32) {
        if let Some(process) = open(pid) {
            // SAFETY: `process` is an open handle with PROCESS_TERMINATE access.
            let _ = unsafe { TerminateProcess(HANDLE(process.as_raw_handle()), 1) };
            // SAFETY: `process` is an open handle with SYNCHRONIZE access.
            unsafe { WaitForSingleObject(HANDLE(process.as_raw_handle()), 5_000) };
        }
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
    }
}
