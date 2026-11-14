//! One ConPTY session: pseudoconsole + child process + per-session Job Object (spec §6.6).

use std::ffi::{OsString, c_void};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::Console::{COORD, HPCON, SetConsoleCtrlHandler};
use windows::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
};
use windows::Win32::System::Pipes::{CreatePipe, PeekNamedPipe};
use windows::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    STARTUPINFOW, UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

use super::api::{CloseFn, ConptyApi, wide_nul};
use super::cmdline::{command_line, environment_block, is_batch_script};
use super::error::ConptyError;

/// Exit code given to every process of a session ended with [`ConptySession::kill`].
pub const KILL_EXIT_CODE: u32 = 1;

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

/// The read side of a session: everything the console host emits, as UTF-8 and VT sequences.
///
/// Reads block. End of stream (`Ok(0)`) arrives once the pseudoconsole is closed and the
/// console host has exited. **Keep reading while the session is alive**: the console host
/// blocks when this pipe is full, and on Windows builds before 26100 a graceful
/// [`ConptySession::close`] cannot finish until the pipe has been drained.
///
/// Dropping the reader does not close the pipe (the session keeps it open); it only means
/// that nobody drains it, so the child eventually blocks on its next write.
#[derive(Debug)]
pub struct OutputReader {
    pipe: Arc<File>,
}

impl Read for OutputReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match (&*self.pipe).read(buf) {
            // The console host closed its end: that is the end of the stream.
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(0),
            other => other,
        }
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
/// once (`TerminateJobObject`), and closing the pseudoconsole is handed to helper threads
/// (`conpty-close`, `conpty-reaper`). The console host exits as soon as its output has been
/// read; if a live [`OutputReader`] has not drained it within two seconds, or there is no
/// reader, the reaper discards the remaining output so that no console host is left behind
/// (with either build: a console host blocked on a full output pipe cannot exit).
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
    output: Arc<File>,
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

        let child = start_child(hpc, &job, &program, &mut command, cwd.as_deref(), env.as_deref());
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

        let output = Arc::new(File::from(output_read));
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
fn teardown(pcon: Pcon, close_fn: CloseFn, output: &Arc<File>, pid: u32) {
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
/// output is discarded here.
fn reap(closing: Option<Receiver<()>>, output: &File, reader_alive: bool, pid: u32) {
    let deadline = Instant::now() + if reader_alive { DROP_READER_GRACE } else { Duration::ZERO };
    while !host_has_exited(output) {
        if Instant::now() >= deadline {
            let mut sink = vec![0u8; 64 * 1024];
            // Ends with an error (broken pipe) when the console host exits.
            while matches!((&*output).read(&mut sink), Ok(n) if n > 0) {}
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

/// Whether the console host has closed its end of the output pipe (it does so by exiting) and
/// everything it wrote has been read: the pipe is then broken, and looking into it fails.
///
/// On a synchronous handle this waits behind a read that is in progress, which is fine on the
/// reaper thread: that read is somebody draining the pipe.
fn host_has_exited(output: &File) -> bool {
    // SAFETY: the handle is open for the duration of the call; every out-pointer is optional
    // and omitted, so nothing is written.
    unsafe { PeekNamedPipe(HANDLE(output.as_raw_handle()), None, 0, None, None, None) }.is_err()
}

fn coord(cols: u16, rows: u16) -> Result<COORD, ConptyError> {
    match (i16::try_from(cols), i16::try_from(rows)) {
        (Ok(x), Ok(y)) if x > 0 && y > 0 => Ok(COORD { X: x, Y: y }),
        _ => Err(ConptyError::InvalidSize { cols, rows }),
    }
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

/// Starts the child attached to `hpc` and inside `job`. Returns its process handle and id.
fn start_child(
    hpc: HPCON,
    job: &OwnedHandle,
    program: &[u16],
    command: &mut [u16],
    cwd: Option<&[u16]>,
    env: Option<&[u16]>,
) -> Result<(OwnedHandle, u32), ConptyError> {
    let jobs = [HANDLE(job.as_raw_handle())];
    let mut attributes = AttributeList::new(2)?;
    // SAFETY: for PSEUDOCONSOLE the value is the HPCON itself, passed as the pointer; for
    // JOB_LIST it is an array of job handles. `jobs` outlives `attributes` (declared first).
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
    }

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
    // out-pointer. No handles are inherited.
    unsafe {
        CreateProcessW(
            PCWSTR(program.as_ptr()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            false,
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
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows::Win32::System::JobObjects::QueryInformationJobObject;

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
        let output = Arc::new(File::from(output_read));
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
