//! One ConPTY session: pseudoconsole + child process + per-session Job Object (spec §6.6).

use std::ffi::{OsString, c_void};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS,
    SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Console::{COORD, HPCON, SetConsoleCtrlHandler};
use windows::Win32::System::JobObjects::IsProcessInJob;
use windows::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject,
};
use windows::Win32::System::Pipes::{CreatePipe, PeekNamedPipe};
use windows::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, UpdateProcThreadAttribute,
    WaitForSingleObject,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::core::BOOL;
use windows::core::{PCWSTR, PWSTR};

use super::api::{CloseFn, ConptyApi, wide_nul};
use super::cmdline::{command_line, environment_block, is_batch_script};
use super::error::ConptyError;

/// Exit code given to every process of a session ended with [`ConptySession::kill`] (or by
/// dropping the session).
///
/// The value is one no program returns by accident, so that a forced end can be told from a
/// program's own exit code (a plain `1` could be either): it is shaped like an NTSTATUS in
/// the customer-defined range (severity "error", customer bit set), and its low bytes spell
/// `KIL`.
pub const KILL_EXIT_CODE: u32 = 0xE04B_494C;

/// How long the reaper thread lets a live [`OutputReader`] drain the output of a dropped
/// session before it discards that output itself.
const DROP_READER_GRACE: Duration = Duration::from_secs(2);

/// How long the reaper thread waits for `ClosePseudoConsole` to return once the output is
/// being discarded, before it logs a warning and gives up.
const DROP_DEADLINE: Duration = Duration::from_secs(5);

/// What to start in a new session. This is the OS-level half of a launch spec (spec §6.6);
/// resolving a program name, rebuilding the environment from the registry, and choosing the
/// working directory happen above this crate.
#[derive(Debug, Clone)]
pub struct SpawnConfig {
    /// Absolute path of the executable. Nothing is searched on `PATH` (spec §13.2).
    pub program: PathBuf,
    /// Arguments after the program name. They are quoted so that the standard Windows
    /// argument parser returns them unchanged.
    ///
    /// `cmd.exe` is the exception, because it reads its command line by rules of its own:
    /// when the program is `cmd.exe`, arguments before `/c` or `/k` must be plain switches,
    /// and the arguments after it are the command and its arguments, one each, quoted so
    /// that `cmd.exe` runs nothing and expands nothing from them (`%` is escaped and adds
    /// `/e:ON`; `!` adds `/v:OFF`; a line break is refused). A ready-made command string
    /// with operators cannot be passed; put it in a script.
    pub args: Vec<OsString>,
    /// Working directory; `None` inherits the caller's.
    pub cwd: Option<PathBuf>,
    /// The complete environment; `None` inherits the caller's.
    pub env: Option<Vec<(OsString, OsString)>>,
    /// Terminal width in columns (`1..=32767`).
    pub cols: u16,
    /// Terminal height in rows (`1..=32767`).
    pub rows: u16,
}

impl SpawnConfig {
    /// A configuration that runs `program` with no arguments in an 80x24 terminal, inheriting
    /// the caller's working directory and environment.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        SpawnConfig {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: None,
            cols: 80,
            rows: 24,
        }
    }
}

/// The read end of a session's output pipe, shared by the [`OutputReader`], the session, and
/// the reaper thread of a dropped session.
#[derive(Debug)]
struct OutputPipe {
    file: File,
    /// Set by the reaper thread of a dropped session **before** it reads anything. From then
    /// on bytes may be missing from what the [`OutputReader`] would see, so the reader
    /// reports an error instead of data.
    discarding: AtomicBool,
}

impl OutputPipe {
    fn new(read_end: OwnedHandle) -> OutputPipe {
        OutputPipe { file: File::from(read_end), discarding: AtomicBool::new(false) }
    }

    /// Reads the next bytes of the stream. `Ok(0)` means that the console host has closed its
    /// end and everything has been read, and nothing else.
    ///
    /// A zero-length read alone does not say that: a zero-length *write* by the console host
    /// arrives as one too, and std reports a broken pipe the same way. The two are told apart
    /// by looking at the pipe.
    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            match (&self.file).read(buf) {
                Ok(0) if !self.host_has_exited() => {}
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Ok(0),
                other => return other,
            }
        }
    }

    /// Whether the console host has closed its end of the pipe (it does so by exiting) and
    /// everything it wrote has been read: the pipe is then broken, and looking into it fails.
    ///
    /// On a synchronous handle this waits behind a read that is in progress on another
    /// thread, so it is never called on the thread that drops a session.
    fn host_has_exited(&self) -> bool {
        // SAFETY: the handle is open for the duration of the call; every out-pointer is
        // optional and omitted, so nothing is written.
        unsafe { PeekNamedPipe(HANDLE(self.file.as_raw_handle()), None, 0, None, None, None) }
            .is_err()
    }
}

/// The read side of a session: everything the console host emits, as UTF-8 and VT sequences.
///
/// Reads block. End of stream (`Ok(0)`) arrives once the pseudoconsole is closed and the
/// console host has exited, and only then: a zero-length write of the console host is not
/// the end. **Keep reading while the session is alive**: the console host blocks when this
/// pipe is full, and on Windows builds before 26100 a graceful [`ConptySession::close`]
/// cannot finish until the pipe has been drained.
///
/// Dropping the reader does not close the pipe (the session keeps it open); it only means
/// that nobody drains it, so the child eventually blocks on its next write.
///
/// **After the session has been dropped** the reader returns the rest of the output and then
/// `Ok(0)` if it keeps reading. If it does not read for two seconds, the session's reaper
/// thread discards the output so that the console host can exit, and from then on every read
/// fails with [`io::ErrorKind::ConnectionAborted`]. The reader never returns bytes from
/// behind a gap. Keep the session until the reader has returned `Ok(0)`.
#[derive(Debug)]
pub struct OutputReader {
    pipe: Arc<OutputPipe>,
}

impl OutputReader {
    fn discarded() -> io::Error {
        io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "the session was dropped and its unread output was discarded",
        )
    }
}

impl Read for OutputReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pipe.discarding.load(Ordering::SeqCst) {
            return Err(Self::discarded());
        }
        let n = self.pipe.read(buf)?;
        // Checked again after the read: the reaper sets the flag before it takes its first
        // byte, so a read that completes with the flag unset saw nothing but contiguous
        // output, and one that completes with it set may come from behind a gap.
        if self.pipe.discarding.load(Ordering::SeqCst) {
            return Err(Self::discarded());
        }
        Ok(n)
    }
}

/// The write side of a session: keyboard input and terminal replies, as UTF-8 and VT
/// sequences. Writing the byte `0x03` delivers `CTRL_C_EVENT` to the foreground processes
/// (spec §6.6 "Interrupt").
///
/// Dropping the writer does not close the input pipe: the session keeps it open. The pinned
/// console host treats end-of-input as "the terminal is gone" and ends every attached process
/// (measured in WP M0-04), which must never happen by accident.
#[derive(Debug)]
pub struct InputWriter {
    pipe: Arc<File>,
}

impl Write for InputWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.pipe).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.pipe).flush()
    }
}

/// Where the pseudoconsole is in its life.
enum Pcon {
    /// Created and usable.
    Open(HPCON),
    /// `ClosePseudoConsole` is running on the helper thread; the channel fires when it returns.
    Closing(Receiver<()>),
    /// `ClosePseudoConsole` has returned.
    Closed,
}

/// A running ConPTY session: the pseudoconsole, the child process, and the Job Object that
/// contains the child and everything it starts (spec §6.6 containment table, §11.2).
///
/// | Domain operation | Method | Mechanism |
/// |---|---|---|
/// | interrupt | write `0x03` to the [`InputWriter`] | console delivers `CTRL_C_EVENT` |
/// | terminate (graceful) | [`close`](Self::close) | `ClosePseudoConsole` → `CTRL_CLOSE_EVENT` |
/// | kill (forced) | [`kill`](Self::kill) | `TerminateJobObject` |
///
/// Dropping the session is a forced end, and it **never blocks**: the job is terminated at
/// once (`TerminateJobObject`, exit code [`KILL_EXIT_CODE`]), and closing the pseudoconsole
/// is handed to helper threads (`conpty-close`, `conpty-reaper`). The console host exits as
/// soon as its output has been read. If a live [`OutputReader`] has not drained it within two
/// seconds, or there is no reader, the reaper discards the remaining output so that no
/// console host is left behind (with either build: a console host blocked on a full output
/// pipe cannot exit); the reader then gets an error, never a stream with a gap in it. **Keep
/// the session until the reader has returned `Ok(0)`.**
pub struct ConptySession {
    /// The pseudoconsole's state. The lock is held across `ResizePseudoConsole` so that a
    /// resize can never use a handle that a concurrent close is releasing.
    pcon: Mutex<Pcon>,
    close_fn: CloseFn,
    resize_fn: super::api::ResizeFn,
    job: OwnedHandle,
    process: OwnedHandle,
    pid: u32,
    /// The read end of the output pipe, shared with the [`OutputReader`], so that the reaper
    /// can discard pending output if nobody else does.
    output: Arc<OutputPipe>,
    /// The write end of the input pipe, shared with the [`InputWriter`], so that the pipe
    /// stays open for as long as the session does.
    input: Arc<File>,
}

impl std::fmt::Debug for ConptySession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = match *self.pcon() {
            Pcon::Open(_) => "open",
            Pcon::Closing(_) => "closing",
            Pcon::Closed => "closed",
        };
        f.debug_struct("ConptySession").field("pid", &self.pid).field("pcon", &state).finish()
    }
}

impl ConptySession {
    /// Creates a pseudoconsole of `cfg.cols` x `cfg.rows` and starts `cfg.program` attached to
    /// it, inside a new Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` (spec §6.6).
    ///
    /// The child joins the job atomically at creation (`PROC_THREAD_ATTRIBUTE_JOB_LIST`), so it
    /// can never start a process outside it. It inherits no handles from the caller.
    ///
    /// Batch scripts (`.bat`, `.cmd`) are refused with [`ConptyError::BatchScript`]: Windows
    /// would run them through `cmd.exe`, whose command-line rules make the quoting used here
    /// unsafe. Start `cmd.exe /d /c …` explicitly instead.
    ///
    /// # Console control events: the caller's contract
    ///
    /// **This clears the calling process's "ignore Ctrl-C" attribute**
    /// (`SetConsoleCtrlHandler(NULL, FALSE)`), process-wide and for good. Children inherit that
    /// attribute, a process started with `CREATE_NEW_PROCESS_GROUP` (as a detached daemon is)
    /// has it set, and a child that inherited it never receives `CTRL_C_EVENT`: the interrupt
    /// of spec §6.6 would silently do nothing in every session. Windows offers no way to read
    /// the attribute or to set it for the child only, so it cannot be restored afterwards.
    ///
    /// A caller that relied on the attribute for its own protection loses it. A process that
    /// spawns sessions must therefore **either have no console of its own** (no console, no
    /// console control events: the daemon is started with `DETACHED_PROCESS` or calls
    /// `FreeConsole`), **or install its own control handler**
    /// (`SetConsoleCtrlHandler(handler, TRUE)` returning `TRUE` for the events it wants to
    /// survive). Registered handlers are not inherited by children and are not touched here.
    pub fn spawn(
        api: &ConptyApi,
        cfg: &SpawnConfig,
    ) -> Result<(ConptySession, OutputReader, InputWriter), ConptyError> {
        Self::spawn_inheriting(api, cfg, &[])
    }

    /// [`spawn`](Self::spawn), and the child inherits the handles in `inherited`, and no
    /// other handle of the caller (spec §4.3 kernel channel).
    ///
    /// The handles are passed with `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`: each is made
    /// inheritable only for the duration of `CreateProcessW` and made non-inheritable again
    /// right after, so that the caller keeps no inheritable handle. The child receives each
    /// under the same handle value. The caller's copies stay open; close them once the child
    /// has been created.
    ///
    /// **Concurrency:** while `CreateProcessW` runs, another thread of the caller that starts a
    /// process with handle inheritance and *without* a handle list would let that process
    /// inherit these handles too. Processes are started here with a handle list; a caller that
    /// starts other processes concurrently must do the same.
    pub fn spawn_inheriting(
        api: &ConptyApi,
        cfg: &SpawnConfig,
        inherited: &[BorrowedHandle<'_>],
    ) -> Result<(ConptySession, OutputReader, InputWriter), ConptyError> {
        let size = coord(cfg.cols, cfg.rows)?;
        if !cfg.program.is_absolute() {
            return Err(ConptyError::NotAbsolute {
                what: "the program",
                path: cfg.program.clone(),
            });
        }
        if is_batch_script(&cfg.program) {
            return Err(ConptyError::BatchScript(cfg.program.clone()));
        }
        let program = wide_nul(cfg.program.as_os_str())?;
        let mut command = command_line(&cfg.program, &cfg.args)?;
        let cwd = cfg.cwd.as_ref().map(|dir| wide_nul(dir.as_os_str())).transpose()?;
        let env = cfg.env.as_ref().map(|vars| environment_block(vars)).transpose()?;
        api.ensure_host()?;

        let (input_read, input_write) = pipe()?;
        let (output_read, output_write) = pipe()?;
        let job = create_kill_on_close_job()?;

        let mut hpc = HPCON::default();
        // SAFETY: `api.create` is the CreatePseudoConsole entry point of a loaded library; both
        // pipe handles are open for the duration of the call and `hpc` is a valid out-pointer.
        unsafe {
            (api.create)(
                size,
                HANDLE(input_read.as_raw_handle()),
                HANDLE(output_write.as_raw_handle()),
                0,
                &mut hpc,
            )
        }
        .ok()
        .map_err(ConptyError::os("CreatePseudoConsole"))?;
        // The console host holds its own duplicates of these two ends. Ours must go, or the
        // reader would never see the end of the stream.
        drop(input_read);
        drop(output_write);

        let child = start_child(
            hpc,
            &job,
            &program,
            &mut command,
            cwd.as_deref(),
            env.as_deref(),
            inherited,
        );
        let (process, pid) = match child {
            Ok(child) => child,
            Err(e) => {
                // Nobody will read the output, so break the pipe first: with it gone the console
                // host cannot block on a write and the in-box ClosePseudoConsole returns.
                drop(output_read);
                // The in-box ClosePseudoConsole waits for the console host to exit, so it runs
                // on a helper thread: a failed spawn must not hold the caller up either.
                close_detached(api.close, hpc);
                return Err(e);
            }
        };

        let output = Arc::new(OutputPipe::new(output_read));
        let input = Arc::new(File::from(input_write));
        tracing::debug!(
            pid,
            cols = cfg.cols,
            rows = cfg.rows,
            build = ?api.build(),
            "conpty session spawned"
        );
        Ok((
            ConptySession {
                pcon: Mutex::new(Pcon::Open(hpc)),
                close_fn: api.close,
                resize_fn: api.resize,
                job,
                process,
                pid,
                output: Arc::clone(&output),
                input: Arc::clone(&input),
            },
            OutputReader { pipe: output },
            InputWriter { pipe: input },
        ))
    }

    /// Process id of the child.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Tells the console host the terminal's new size; attached programs observe it as a
    /// window-size change. Fails with [`ConptyError::Closed`] after [`close`](Self::close).
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), ConptyError> {
        let size = coord(cols, rows)?;
        let pcon = self.pcon();
        let Pcon::Open(hpc) = *pcon else {
            return Err(ConptyError::Closed);
        };
        // SAFETY: `hpc` is open: it is closed only after the state has left `Open`, which
        // needs the lock held here until the call has returned.
        unsafe { (self.resize_fn)(hpc, size) }.ok().map_err(ConptyError::os("ResizePseudoConsole"))
    }

    /// The pseudoconsole state. A poisoned lock is taken over: no code panics while holding
    /// it, and the state stays meaningful either way.
    fn pcon(&self) -> MutexGuard<'_, Pcon> {
        self.pcon.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts the graceful end (spec §6.6): `ClosePseudoConsole`, which makes the console host
    /// send `CTRL_CLOSE_EVENT` to every attached process and then exit. Idempotent.
    ///
    /// This call never blocks. `ClosePseudoConsole` runs on a helper thread because the in-box
    /// implementation before Windows build 26100 does not return until the console host has
    /// exited, and the host cannot exit while its output pipe is full. The caller must keep
    /// draining the [`OutputReader`] (until end of stream) and can observe progress with
    /// [`wait_closed`](Self::wait_closed) and [`wait`](Self::wait). Windows gives a process
    /// about five seconds to handle `CTRL_CLOSE_EVENT` before terminating it; whatever is still
    /// alive after that can be ended with [`kill`](Self::kill).
    pub fn close(&mut self) -> Result<(), ConptyError> {
        self.close_shared()
    }

    /// [`close`](Self::close) for callers that share the session between threads: the
    /// cross-platform `Pty` ends a session through `&self`.
    pub(crate) fn close_shared(&self) -> Result<(), ConptyError> {
        let mut pcon = self.pcon();
        let Pcon::Open(hpc) = *pcon else {
            return Ok(());
        };
        // The state leaves `Open` only if the helper thread exists, and while the lock is
        // held: nobody else can see the handle as open once the thread may be closing it.
        *pcon = Pcon::Closing(close_on_thread(self.close_fn, hpc)?);
        Ok(())
    }

    /// Whether [`close`](Self::close) has been called (or the session never had an open
    /// pseudoconsole to close).
    pub(crate) fn is_closed(&self) -> bool {
        !matches!(*self.pcon(), Pcon::Open(_))
    }

    /// Writes `bytes` to the session's input, as an [`InputWriter`] does.
    pub(crate) fn write_input(&self, bytes: &[u8]) -> io::Result<()> {
        (&*self.input).write_all(bytes)
    }

    /// Waits up to `timeout` for the `ClosePseudoConsole` call started by
    /// [`close`](Self::close) to return. Returns `false` if it has not (or if `close` was
    /// never called).
    pub fn wait_closed(&mut self, timeout: Duration) -> bool {
        let pcon = self.pcon.get_mut().unwrap_or_else(PoisonError::into_inner);
        match pcon {
            Pcon::Open(_) => false,
            Pcon::Closed => true,
            Pcon::Closing(done) => match done.recv_timeout(timeout) {
                // Disconnected means the helper thread is gone, so the call has returned.
                Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                    *pcon = Pcon::Closed;
                    true
                }
                Err(RecvTimeoutError::Timeout) => false,
            },
        }
    }

    /// Forced end (spec §6.6): terminates every process in the session's Job Object with
    /// [`KILL_EXIT_CODE`]. Idempotent. The pseudoconsole stays open until
    /// [`close`](Self::close) or drop.
    pub fn kill(&self) -> Result<(), ConptyError> {
        // SAFETY: the job handle is owned by `self` and open.
        unsafe { TerminateJobObject(HANDLE(self.job.as_raw_handle()), KILL_EXIT_CODE) }
            .map_err(ConptyError::os("TerminateJobObject"))
    }

    /// Duplicates `handle` into the running process `pid` of this session, **not inheritable**,
    /// and returns its value there. `pid` is the child or any process in the session's Job
    /// Object; membership is checked on the opened process itself (`IsProcessInJob`), so a
    /// process id that was reused by a process outside the job is refused
    /// ([`ConptyError::NotInSession`]). The caller keeps its own copy of `handle`.
    pub fn hand_over(&self, pid: u32, handle: BorrowedHandle<'_>) -> Result<usize, ConptyError> {
        // The child itself: its handle is at hand (and it is in the job by construction).
        let opened;
        let target = if pid == self.pid {
            HANDLE(self.process.as_raw_handle())
        } else {
            // SAFETY: no preconditions; a returned handle is open and owned by nobody else.
            let raw = unsafe {
                OpenProcess(PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
            }
            .map_err(|_| ConptyError::NotInSession { pid })?;
            // SAFETY: OpenProcess succeeded, so the handle is open and owned by nobody else.
            opened = unsafe { OwnedHandle::from_raw_handle(raw.0) };
            let mut member = BOOL(0);
            // SAFETY: both handles are open; `member` is a valid out-pointer.
            unsafe {
                IsProcessInJob(
                    HANDLE(opened.as_raw_handle()),
                    Some(HANDLE(self.job.as_raw_handle())),
                    &mut member,
                )
            }
            .map_err(ConptyError::os("IsProcessInJob"))?;
            if !member.as_bool() {
                return Err(ConptyError::NotInSession { pid });
            }
            HANDLE(opened.as_raw_handle())
        };
        let mut duplicate = HANDLE::default();
        // SAFETY: the source handle is open in this process, the target process handle is open
        // with PROCESS_DUP_HANDLE, and `duplicate` is a valid out-pointer. `false`: the copy is
        // not inheritable.
        unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                HANDLE(handle.as_raw_handle()),
                target,
                &mut duplicate,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
        }
        .map_err(ConptyError::os("DuplicateHandle"))?;
        Ok(duplicate.0 as usize)
    }

    /// Number of processes that are running in the session's Job Object right now: the
    /// child and everything it started that has not left the job (spec §6.6 "Containment").
    /// Zero once all of them have ended. The console host is not in the job.
    pub fn active_processes(&self) -> Result<u32, ConptyError> {
        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the job handle is owned by `self` and open; the pointer and the length
        // describe `accounting`, which is the structure this information class fills.
        unsafe {
            QueryInformationJobObject(
                Some(HANDLE(self.job.as_raw_handle())),
                JobObjectBasicAccountingInformation,
                (&raw mut accounting).cast::<c_void>(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                None,
            )
        }
        .map_err(ConptyError::os("QueryInformationJobObject"))?;
        Ok(accounting.ActiveProcesses)
    }

    /// Returns the child's exit code if it has exited, without blocking.
    pub fn try_wait(&self) -> Result<Option<u32>, ConptyError> {
        self.wait_millis(0)
    }

    /// Waits up to `timeout` for the child to exit and returns its exit code, or `None` if it
    /// is still running.
    pub fn wait(&self, timeout: Duration) -> Result<Option<u32>, ConptyError> {
        // INFINITE (u32::MAX) is reserved, so clamp just below it (about 49 days).
        let millis = timeout.as_millis().min(u128::from(INFINITE - 1)) as u32;
        self.wait_millis(millis)
    }

    fn wait_millis(&self, millis: u32) -> Result<Option<u32>, ConptyError> {
        let process = HANDLE(self.process.as_raw_handle());
        // SAFETY: the process handle is owned by `self` and open.
        let event = unsafe { WaitForSingleObject(process, millis) };
        if event == WAIT_TIMEOUT {
            return Ok(None);
        }
        if event != WAIT_OBJECT_0 {
            return Err(ConptyError::Os {
                op: "WaitForSingleObject",
                source: windows::core::Error::from_thread(),
            });
        }
        let mut code = 0u32;
        // SAFETY: the process handle is open and `code` is a valid out-pointer.
        unsafe { GetExitCodeProcess(process, &mut code) }
            .map_err(ConptyError::os("GetExitCodeProcess"))?;
        Ok(Some(code))
    }
}

impl Drop for ConptySession {
    /// Forced end, without blocking the caller. Terminates the job (a non-blocking call),
    /// then hands the pseudoconsole to [`teardown`], which closes it on helper threads so that
    /// no console host outlives the session. The job and process handles close with the
    /// struct; `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` is the second line of defence.
    fn drop(&mut self) {
        if let Err(error) = self.kill() {
            tracing::warn!(pid = self.pid, %error, "conpty drop: cannot terminate the job");
        }
        let pcon = self.pcon.get_mut().unwrap_or_else(PoisonError::into_inner);
        let pcon = std::mem::replace(pcon, Pcon::Closed);
        teardown(pcon, self.close_fn, &self.output, self.pid);
    }
}

/// Runs `ClosePseudoConsole` on a helper thread and returns a channel that fires when the call
/// has returned. The in-box implementation before Windows build 26100 does not return until
/// the console host has exited, and the host cannot exit while its output pipe is full.
fn close_on_thread(close_fn: CloseFn, hpc: HPCON) -> Result<Receiver<()>, ConptyError> {
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("conpty-close".into())
        .spawn(move || {
            // SAFETY: `hpc` is open and this is the only call that closes it: its owner gave
            // the handle up when it asked for this thread.
            unsafe { close_fn(hpc) };
            // The receiver is gone if nobody waits for the close any more.
            let _ = done_tx.send(());
        })
        .map_err(ConptyError::Thread)?;
    Ok(done_rx)
}

/// Closes a pseudoconsole nobody will use or read from (a failed spawn), without making the
/// caller wait for it.
fn close_detached(close_fn: CloseFn, hpc: HPCON) {
    if let Err(error) = close_on_thread(close_fn, hpc) {
        // No thread to be had. The output pipe is already broken, so the console host cannot
        // block on it and the call returns as soon as the host has exited.
        tracing::warn!(%error, "conpty: closing the pseudoconsole of a failed spawn inline");
        // SAFETY: `hpc` is open, the helper thread does not exist, and nobody else has it.
        unsafe { close_fn(hpc) };
    }
}

/// Ends the pseudoconsole of a dropped session without blocking the caller (review follow-up
/// 5 of WP M1-07; spec §4.5 "termination is explicit", so drop is the safety net only).
///
/// `ClosePseudoConsole` runs on the `conpty-close` thread (it may already be running there, or
/// have finished). A `conpty-reaper` thread then sees to it that the console host really goes
/// away ([`reap`]). Nothing here touches the output pipe on the caller's thread: even looking
/// at it would wait behind a reader that is blocked in a read.
fn teardown(pcon: Pcon, close_fn: CloseFn, output: &Arc<OutputPipe>, pid: u32) {
    let closing = match pcon {
        Pcon::Closed => None,
        Pcon::Closing(done) => Some(done),
        Pcon::Open(hpc) => match close_on_thread(close_fn, hpc) {
            Ok(done) => Some(done),
            Err(error) => {
                // Without the helper thread the close cannot be made safe against a full
                // output pipe. The console host exits when this process does.
                tracing::error!(pid, %error, "conpty drop: pseudoconsole left open");
                return;
            }
        },
    };
    // Counted before the reaper takes its own reference to the pipe.
    let reader_alive = Arc::strong_count(output) > 1;
    let output = Arc::clone(output);
    let reaper = std::thread::Builder::new()
        .name("conpty-reaper".into())
        .spawn(move || reap(closing, &output, reader_alive, pid));
    if let Err(error) = reaper {
        tracing::error!(pid, %error, "conpty drop: cannot start the reaper thread");
    }
}

/// The body of the `conpty-reaper` thread: waits until the console host of a closed
/// pseudoconsole has exited, and makes that possible if nobody else does.
///
/// A console host cannot exit while it is blocked writing to a full output pipe: the in-box
/// `ClosePseudoConsole` does not even return until then, and the pinned host, whose close
/// returns at once, stays behind as a process. So a live reader gets [`DROP_READER_GRACE`] to
/// drain what the host still has to say; if there is no reader, or it is not reading, the
/// output is discarded here. The reader is told first (`OutputPipe::discarding`), so that it
/// never hands out bytes from behind the gap this makes.
fn reap(closing: Option<Receiver<()>>, output: &OutputPipe, reader_alive: bool, pid: u32) {
    let deadline = Instant::now() + if reader_alive { DROP_READER_GRACE } else { Duration::ZERO };
    while !output.host_has_exited() {
        if Instant::now() >= deadline {
            output.discarding.store(true, Ordering::SeqCst);
            let mut sink = vec![0u8; 64 * 1024];
            // Ends when the console host has exited (or the pipe fails otherwise).
            while matches!(output.read(&mut sink), Ok(n) if n > 0) {}
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if let Some(done) = closing
        && matches!(done.recv_timeout(DROP_DEADLINE), Err(RecvTimeoutError::Timeout))
    {
        tracing::warn!(pid, "conpty drop: ClosePseudoConsole has not returned");
    }
}

fn coord(cols: u16, rows: u16) -> Result<COORD, ConptyError> {
    match (i16::try_from(cols), i16::try_from(rows)) {
        (Ok(x), Ok(y)) if x > 0 && y > 0 => Ok(COORD { X: x, Y: y }),
        _ => Err(ConptyError::InvalidSize { cols, rows }),
    }
}

/// An anonymous pipe for a handle a child inherits (`crate::anonymous_pipe`): `(read end,
/// write end)`, neither inheritable.
pub(crate) fn anonymous_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut read = HANDLE::default();
    let mut write = HANDLE::default();
    // SAFETY: both out-pointers are valid for the duration of the call. No security
    // attributes: neither handle is inheritable.
    if unsafe { CreatePipe(&mut read, &mut write, None, 0) }.is_err() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreatePipe succeeded, so both handles are open and owned by nobody else.
    Ok(unsafe { (OwnedHandle::from_raw_handle(read.0), OwnedHandle::from_raw_handle(write.0)) })
}

/// Creates an anonymous pipe and returns `(read end, write end)`. Neither end is inheritable.
///
/// The buffer size is the system default: 4 KiB, 64 KiB, and 1 MiB output pipes gave the same
/// throughput with both builds (M0-04 spike report).
fn pipe() -> Result<(OwnedHandle, OwnedHandle), ConptyError> {
    let mut read = HANDLE::default();
    let mut write = HANDLE::default();
    // SAFETY: both out-pointers are valid for the duration of the call.
    unsafe { CreatePipe(&mut read, &mut write, None, 0) }.map_err(ConptyError::os("CreatePipe"))?;
    // SAFETY: CreatePipe succeeded, so both handles are open and owned by nobody else.
    Ok(unsafe { (OwnedHandle::from_raw_handle(read.0), OwnedHandle::from_raw_handle(write.0)) })
}

/// Creates the per-session Job Object (spec §6.6, §11.2).
fn create_kill_on_close_job() -> Result<OwnedHandle, ConptyError> {
    // SAFETY: no security attributes and no name: an anonymous job nobody else can open.
    let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }
        .map_err(ConptyError::os("CreateJobObjectW"))?;
    // SAFETY: CreateJobObjectW succeeded, so the handle is open and owned by nobody else.
    let job = unsafe { OwnedHandle::from_raw_handle(job.0) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the job handle is open; the pointer and length describe `limits`, which is the
    // structure JobObjectExtendedLimitInformation expects.
    unsafe {
        SetInformationJobObject(
            HANDLE(job.as_raw_handle()),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast::<c_void>(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
    .map_err(ConptyError::os("SetInformationJobObject"))?;
    Ok(job)
}

/// An initialized `PROC_THREAD_ATTRIBUTE_LIST`, deleted on drop.
struct AttributeList {
    /// Backing storage; `usize` elements give the alignment the OS structure needs.
    storage: Vec<usize>,
}

impl AttributeList {
    fn new(attributes: u32) -> Result<AttributeList, ConptyError> {
        let mut bytes = 0usize;
        // SAFETY: a null list with a valid size pointer asks for the required size. The call
        // reports ERROR_INSUFFICIENT_BUFFER by design, so its result is not an error here.
        let _ = unsafe { InitializeProcThreadAttributeList(None, attributes, None, &mut bytes) };
        if bytes == 0 {
            return Err(ConptyError::Os {
                op: "InitializeProcThreadAttributeList(size)",
                source: windows::core::Error::from_thread(),
            });
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
        // SAFETY: `storage` is writable, suitably aligned, and at least `bytes` long.
        unsafe { InitializeProcThreadAttributeList(Some(list), attributes, None, &mut bytes) }
            .map_err(ConptyError::os("InitializeProcThreadAttributeList"))?;
        Ok(AttributeList { storage })
    }

    fn as_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.storage.as_mut_ptr().cast())
    }

    /// Sets one attribute.
    ///
    /// # Safety
    /// `value` must be what `attribute` expects, `bytes` long, and — because the list stores
    /// the pointer, not a copy — valid until the list is dropped.
    unsafe fn set(
        &mut self,
        attribute: u32,
        value: *const c_void,
        bytes: usize,
    ) -> Result<(), ConptyError> {
        // SAFETY: the list is initialized; the caller guarantees `value` and `bytes`.
        unsafe {
            UpdateProcThreadAttribute(
                self.as_ptr(),
                0,
                attribute as usize,
                Some(value),
                bytes,
                None,
                None,
            )
        }
        .map_err(ConptyError::os("UpdateProcThreadAttribute"))
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: the list was initialized in `new` and is deleted exactly once.
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}

/// Makes the handles in `handles` inheritable for as long as it lives, and non-inheritable
/// again when dropped (also when process creation fails).
struct InheritableWhileAlive<'a> {
    handles: &'a [HANDLE],
}

impl<'a> InheritableWhileAlive<'a> {
    fn new(handles: &'a [HANDLE]) -> Result<InheritableWhileAlive<'a>, ConptyError> {
        for (done, &handle) in handles.iter().enumerate() {
            // SAFETY: the handle is open (borrowed from the caller for the whole spawn); only
            // its inherit flag changes.
            let set =
                unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT) };
            if let Err(source) = set {
                // Undo what was done so far.
                drop(InheritableWhileAlive { handles: &handles[..done] });
                return Err(ConptyError::Os { op: "SetHandleInformation", source });
            }
        }
        Ok(InheritableWhileAlive { handles })
    }
}

impl Drop for InheritableWhileAlive<'_> {
    fn drop(&mut self) {
        for &handle in self.handles {
            // SAFETY: as in `new`; clearing the flag cannot affect anything but inheritance.
            let cleared =
                unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) };
            if let Err(error) = cleared {
                tracing::warn!(%error, "conpty: an inherited handle stays inheritable");
            }
        }
    }
}

/// Starts the child attached to `hpc` and inside `job`, inheriting exactly the handles in
/// `inherited`. Returns its process handle and id.
fn start_child(
    hpc: HPCON,
    job: &OwnedHandle,
    program: &[u16],
    command: &mut [u16],
    cwd: Option<&[u16]>,
    env: Option<&[u16]>,
    inherited: &[BorrowedHandle<'_>],
) -> Result<(OwnedHandle, u32), ConptyError> {
    let jobs = [HANDLE(job.as_raw_handle())];
    let handles: Vec<HANDLE> =
        inherited.iter().map(|handle| HANDLE(handle.as_raw_handle())).collect();
    let inherit = !handles.is_empty();
    let mut attributes = AttributeList::new(if inherit { 3 } else { 2 })?;
    // SAFETY: for PSEUDOCONSOLE the value is the HPCON itself, passed as the pointer; for
    // JOB_LIST it is an array of job handles; for HANDLE_LIST an array of handles. `jobs` and
    // `handles` outlive `attributes` (declared first).
    unsafe {
        attributes.set(
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
            hpc.0 as *const c_void,
            size_of::<HPCON>(),
        )?;
        attributes.set(
            PROC_THREAD_ATTRIBUTE_JOB_LIST,
            jobs.as_ptr().cast::<c_void>(),
            size_of_val(&jobs),
        )?;
        if inherit {
            attributes.set(
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                handles.as_ptr().cast::<c_void>(),
                size_of_val(handles.as_slice()),
            )?;
        }
    }
    // A handle in the list must be inheritable while the process is created, and only then.
    let _inheritable = InheritableWhileAlive::new(&handles)?;

    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    // The flag with three null handles makes the child take its standard handles from the
    // pseudoconsole. Without it, a caller whose own stdio is redirected (a test runner, a
    // service) would leak its handle values into the child.
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.lpAttributeList = attributes.as_ptr();
    let mut info = PROCESS_INFORMATION::default();

    // A process inherits its parent's "ignore Ctrl-C" attribute, and a process started with
    // CREATE_NEW_PROCESS_GROUP (as a detached daemon typically is) has it set. A child that
    // inherited it would never receive CTRL_C_EVENT: the interrupt of spec §6.6 would silently
    // do nothing. The attribute can only be cleared on the parent, so clear it here.
    // SAFETY: a null handler with `add = false` only clears that attribute of this process.
    unsafe { SetConsoleCtrlHandler(None, false) }
        .map_err(ConptyError::os("SetConsoleCtrlHandler"))?;

    // SAFETY: every string is NUL-terminated UTF-16 and outlives the call; `command` is
    // mutable as CreateProcessW requires; the environment block is double-NUL-terminated
    // UTF-16 (CREATE_UNICODE_ENVIRONMENT); `startup` is a STARTUPINFOEXW with a matching `cb`
    // (EXTENDED_STARTUPINFO_PRESENT) whose attribute list is alive; `info` is a valid
    // out-pointer. Handles are inherited only when a handle list restricts them to `inherited`;
    // the standard handles are null (STARTF_USESTDHANDLES), so the child takes them from the
    // pseudoconsole either way.
    unsafe {
        CreateProcessW(
            PCWSTR(program.as_ptr()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            inherit,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            env.map(|block| block.as_ptr().cast::<c_void>()),
            cwd.map_or(PCWSTR::null(), |dir| PCWSTR(dir.as_ptr())),
            (&raw const startup).cast::<STARTUPINFOW>(),
            &mut info,
        )
    }
    .map_err(ConptyError::os("CreateProcessW"))?;

    // SAFETY: CreateProcessW succeeded, so both handles are open and owned by nobody else.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(info.hProcess.0),
            OwnedHandle::from_raw_handle(info.hThread.0),
        )
    };
    drop(thread);
    Ok((process, info.dwProcessId))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spec §6.6: the per-session job must end everything in it when its last handle closes,
    /// which is what keeps a crashed owner from leaving session processes behind.
    #[test]
    fn session_job_has_kill_on_job_close() {
        let job = create_kill_on_close_job().expect("create the job");
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // SAFETY: the job handle is open; the pointer and length describe `limits`.
        unsafe {
            QueryInformationJobObject(
                Some(HANDLE(job.as_raw_handle())),
                JobObjectExtendedLimitInformation,
                (&raw mut limits).cast::<c_void>(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                None,
            )
        }
        .expect("query the job");
        assert!(
            limits.BasicLimitInformation.LimitFlags.contains(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)
        );
    }

    #[test]
    fn sizes_must_fit_a_console_coordinate() {
        assert_eq!(coord(80, 24).expect("valid"), COORD { X: 80, Y: 24 });
        assert_eq!(coord(32_767, 1).expect("valid"), COORD { X: 32_767, Y: 1 });
        for (cols, rows) in [(0, 24), (80, 0), (32_768, 24), (80, u16::MAX)] {
            assert!(matches!(coord(cols, rows), Err(ConptyError::InvalidSize { .. })));
        }
    }

    /// Set by the fake console host once it has written everything and gone away.
    static FAKE_HOST_GONE: AtomicBool = AtomicBool::new(false);
    /// Set when the fake `ClosePseudoConsole` has returned.
    static FAKE_CLOSE_RETURNED: AtomicBool = AtomicBool::new(false);

    /// Behaves like the in-box `ClosePseudoConsole` before Windows build 26100: it does not
    /// return until the console host has exited.
    unsafe extern "system" fn blocking_close(_hpc: HPCON) {
        while !FAKE_HOST_GONE.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        FAKE_CLOSE_RETURNED.store(true, Ordering::SeqCst);
    }

    /// Review follow-up 5 (WP M1-07): the teardown of a dropped session never blocks the
    /// caller, even when `ClosePseudoConsole` blocks and nobody reads the output, and it still
    /// completes: the reaper thread discards the output so that the console host can exit.
    #[test]
    fn teardown_never_blocks_and_drains_unread_output() {
        let (output_read, output_write) = pipe().expect("pipe");
        // The fake console host: it has 256 KiB to say (far more than the pipe holds), so it
        // can only finish if somebody reads, and "exits" when it has said it all.
        let host = std::thread::spawn(move || {
            let mut pipe = File::from(output_write);
            let wrote = pipe.write_all(&vec![b'x'; 256 * 1024]);
            drop(pipe);
            FAKE_HOST_GONE.store(true, Ordering::SeqCst);
            wrote
        });
        // Let the host fill the pipe and block on it.
        std::thread::sleep(Duration::from_millis(100));
        assert!(!FAKE_HOST_GONE.load(Ordering::SeqCst), "the pipe must be full by now");

        // No `OutputReader` exists: the session holds the only reference to the pipe.
        let output = Arc::new(OutputPipe::new(output_read));
        let started = Instant::now();
        teardown(Pcon::Open(HPCON(0x1234)), blocking_close, &output, 0);
        let took = started.elapsed();
        assert!(took < Duration::from_millis(100), "teardown blocked its caller for {took:?}");
        assert!(
            !FAKE_CLOSE_RETURNED.load(Ordering::SeqCst),
            "the close cannot have finished yet: this test would prove nothing"
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        while !FAKE_CLOSE_RETURNED.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the reaper never drained the output");
            std::thread::sleep(Duration::from_millis(5));
        }
        host.join().expect("host thread").expect("the host wrote everything");
    }

    /// A message-type pipe, read end and write end. A zero-length write on it completes a
    /// read with zero bytes. (On the anonymous byte pipes this module creates for ConPTY, a
    /// zero-length write did not complete a pending read at all when tried in WP M1-07; the
    /// reader must not depend on that.)
    fn message_pipe(tag: &str) -> (OwnedHandle, OwnedHandle) {
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_INBOUND,
        };
        use windows::Win32::System::Pipes::{
            CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE,
            PIPE_WAIT,
        };

        let name = format!(r"\\.\pipe\console-pty-test-{}-{tag}", std::process::id());
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: the name is NUL-terminated and outlives the call; no security attributes.
        let server = unsafe {
            CreateNamedPipeW(
                PCWSTR(wide.as_ptr()),
                PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                4096,
                4096,
                0,
                None,
            )
        };
        assert!(!server.is_invalid(), "CreateNamedPipeW: {}", io::Error::last_os_error());
        // SAFETY: the call succeeded, so the handle is open and owned by nobody else.
        let server = unsafe { OwnedHandle::from_raw_handle(server.0) };
        let client = std::fs::OpenOptions::new().write(true).open(&name).expect("connect");
        (server, OwnedHandle::from(client))
    }

    /// Writes `bytes` with exactly one `WriteFile` call, also when `bytes` is empty.
    fn write_once(pipe: &OwnedHandle, bytes: &[u8]) {
        use windows::Win32::Storage::FileSystem::WriteFile;
        let mut written = 0u32;
        // SAFETY: the handle is open; the buffer and the out-pointer are valid for the call.
        unsafe { WriteFile(HANDLE(pipe.as_raw_handle()), Some(bytes), Some(&mut written), None) }
            .expect("WriteFile");
        assert_eq!(written as usize, bytes.len());
    }

    /// Review finding 7 of WP M1-07: a zero-length write by the other end completes a read
    /// with zero bytes, which is also how std reports the end of a pipe. Only the real end
    /// may be reported as `Ok(0)`.
    #[test]
    fn a_zero_length_write_is_not_the_end_of_the_output() {
        // First the premise, on a bare pipe: the zero-length write does arrive as `Ok(0)`.
        let (read_end, write_end) = message_pipe("premise");
        let (seen_tx, seen_rx) = mpsc::channel();
        let raw = File::from(read_end);
        std::thread::spawn(move || seen_tx.send((&raw).read(&mut [0u8; 16])));
        std::thread::sleep(Duration::from_millis(150));
        write_once(&write_end, b"");
        let premise = seen_rx.recv_timeout(Duration::from_secs(5));
        // Closing the write end releases the reader thread whatever happened.
        drop(write_end);
        let premise =
            premise.expect("a zero-length write must complete a pending read").expect("read");
        assert_eq!(premise, 0, "this test proves nothing unless the read sees zero bytes");

        // Now through the reader: empty writes in between change nothing, and the end is
        // reported once the write end is gone.
        let (read_end, write_end) = message_pipe("reader");
        let mut reader = OutputReader { pipe: Arc::new(OutputPipe::new(read_end)) };
        let (all_tx, all_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut all = Vec::new();
            let mut buf = [0u8; 16];
            let outcome = loop {
                match reader.read(&mut buf) {
                    Ok(0) => break Ok(all),
                    Ok(n) => all.extend_from_slice(&buf[..n]),
                    Err(error) => break Err(error),
                }
            };
            all_tx.send(outcome)
        });
        let parts: [&[u8]; 6] = [b"", b"abc", b"", b"", b"def", b""];
        for part in parts {
            // Each write meets a reader that is already waiting.
            std::thread::sleep(Duration::from_millis(50));
            write_once(&write_end, part);
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(all_rx.try_recv().is_err(), "the reader must still be waiting for more");
        drop(write_end);
        let all =
            all_rx.recv_timeout(Duration::from_secs(5)).expect("the reader ends").expect("read");
        assert_eq!(all, b"abcdef");
    }

    /// Review finding 2 of WP M1-07: when the reaper of a dropped session has to discard
    /// output because a live reader does not read, that reader gets an error from then on.
    /// It never gets bytes from behind the gap.
    #[test]
    fn a_reader_never_sees_output_from_behind_what_the_reaper_discarded() {
        unsafe extern "system" fn close_at_once(_hpc: HPCON) {}

        let (read_end, write_end) = pipe().expect("pipe");
        let output = Arc::new(OutputPipe::new(read_end));
        let mut reader = OutputReader { pipe: Arc::clone(&output) };
        // The fake console host numbers its output, so that a gap would show.
        let host = std::thread::spawn(move || {
            let mut pipe = File::from(write_end);
            (0..20_000u32).try_for_each(|i| pipe.write_all(format!("{i:07}\n").as_bytes()))
        });

        // The reader takes the first lines, as a daemon thread would, and then stalls.
        let mut seen = vec![0u8; 800];
        reader.read_exact(&mut seen).expect("the first hundred lines");
        let expected: String = (0..100u32).map(|i| format!("{i:07}\n")).collect();
        assert_eq!(seen, expected.as_bytes());

        let started = Instant::now();
        teardown(Pcon::Open(HPCON(0x1234)), close_at_once, &output, 0);
        assert!(started.elapsed() < Duration::from_millis(100), "teardown blocked");
        // After the grace period the reaper discards the rest, and the fake host finishes.
        host.join().expect("host thread").expect("the host wrote everything");
        assert!(started.elapsed() >= DROP_READER_GRACE, "the reader was not given its grace");

        let mut buf = [0u8; 64];
        for _ in 0..3 {
            let error = reader.read(&mut buf).expect_err("no data after a gap");
            assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted, "{error}");
        }
    }

    /// The daemon moves sessions and their pipe ends between threads, and shares a session
    /// between the thread that waits for the child and the one that ends it.
    #[test]
    fn session_types_can_cross_threads() {
        fn assert_send<T: Send>() {}
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ConptySession>();
        assert_send::<OutputReader>();
        assert_send::<InputWriter>();
        assert_send_sync::<ConptyApi>();
    }
}
