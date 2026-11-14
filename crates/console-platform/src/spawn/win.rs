//! Windows: detached process creation and job escape (spec §6.7, §14.3 Spike C, §19 risk
//! "Windows job-object teardown").
//!
//! Job rules that shape this code (Microsoft Learn, "Job Objects" and "Nested Jobs"):
//!
//! * a child process joins every job of its parent unless it breaks away;
//! * `CREATE_BREAKAWAY_FROM_JOB` fails with `ERROR_ACCESS_DENIED` when the parent's immediate
//!   job does not allow breakaway;
//! * in a hierarchy of nested jobs the child breaks away only "until it reaches a job that does
//!   not permit breakaway", so a successful breakaway can still leave the child in an outer
//!   job. That is why the child is created suspended and checked before it is allowed to run.
//!
//! Every process is created suspended and owned by a guard that terminates it unless it is
//! resumed, so no error path leaves a suspended process behind.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::iter;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;

use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, HANDLE, HANDLE_FLAG_INHERIT};
use windows::Win32::Foundation::{MAX_PATH, SetHandleInformation};
use windows::Win32::System::JobObjects::IsProcessInJob;
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED,
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcess, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use super::{BrokerHelper, DetachedCommand, SpawnError, SpawnMethod, Spawned, broker};
use crate::dirs::win::{io_error, wide};

/// `CreateProcessW` accepts at most 32,767 characters, including the terminator.
const MAX_COMMAND_LINE: usize = 32_767;

/// Everything `CreateProcessW` needs, already in UTF-16. This is also what the launcher hands
/// to the broker helper, so that both create the process in exactly the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Plan {
    /// Application path, NUL-terminated.
    pub(super) program: Vec<u16>,
    /// Quoted command line, NUL-terminated.
    pub(super) command_line: Vec<u16>,
    /// Environment block: `NAME=value\0` entries followed by a final `\0`.
    pub(super) env_block: Vec<u16>,
    /// Working directory, NUL-terminated.
    pub(super) cwd: Vec<u16>,
    /// Log file path, NUL-terminated.
    pub(super) log_file: Vec<u16>,
}

/// The result of starting a [`Plan`].
#[derive(Debug, Clone, Copy)]
pub(super) struct Outcome {
    pub(super) pid: u32,
    pub(super) method: SpawnMethod,
    /// Whether the new process is a member of any job.
    pub(super) in_job: bool,
}

/// Entry point for [`super::spawn_detached_with`].
pub(super) fn spawn(
    cmd: &DetachedCommand,
    helper: Option<&BrokerHelper>,
) -> Result<Spawned, SpawnError> {
    let plan = Plan::new(cmd)?;
    let outcome = match start(&plan, helper, &|_| true) {
        Ok(outcome) => outcome,
        Err(StartFailure::Error(error)) => return Err(error),
        // Unreachable with a commit function that always agrees; reported rather than assumed.
        Err(StartFailure::NotCommitted) => {
            return Err(SpawnError::Start {
                program: cmd.program.clone(),
                source: io::Error::other("the start was not committed"),
            });
        }
    };
    tracing::debug!(
        pid = outcome.pid,
        method = %outcome.method,
        in_job = outcome.in_job,
        "started detached process"
    );
    Ok(Spawned { pid: outcome.pid, method: outcome.method })
}

impl Plan {
    pub(super) fn new(cmd: &DetachedCommand) -> Result<Self, SpawnError> {
        let mut command_line = Vec::new();
        append_argument(&mut command_line, cmd.program.as_os_str(), true);
        for arg in &cmd.args {
            command_line.push(u16::from(b' '));
            append_argument(&mut command_line, arg, false);
        }
        command_line.push(0);
        if command_line.len() > MAX_COMMAND_LINE {
            return Err(SpawnError::InvalidCommand(
                "the command line is longer than 32,767 characters",
            ));
        }
        let cwd = match &cmd.cwd {
            Some(cwd) => wide(cwd.as_os_str()),
            None => system_directory().map_err(SpawnError::Stdio)?,
        };
        Ok(Self {
            program: wide(cmd.program.as_os_str()),
            command_line,
            env_block: environment_block(std::env::vars_os(), &cmd.env),
            cwd,
            log_file: wide(cmd.log_file.as_os_str()),
        })
    }

    /// The program path, for error messages.
    fn program_path(&self) -> PathBuf {
        from_wide(&self.program)
    }

    /// Checks the invariants `CreateProcessW` relies on. A plan decoded from the broker's
    /// shared block is untrusted until this passes.
    pub(super) fn is_well_formed(&self) -> bool {
        let terminated =
            |text: &[u16]| text.last() == Some(&0) && !text[..text.len() - 1].contains(&0);
        terminated(&self.program)
            && terminated(&self.command_line)
            && self.command_line.len() <= MAX_COMMAND_LINE
            && terminated(&self.cwd)
            && terminated(&self.log_file)
            && self.env_block.ends_with(&[0, 0])
    }
}

/// A NUL-terminated UTF-16 string as a path.
fn from_wide(text: &[u16]) -> PathBuf {
    let end = text.iter().position(|&unit| unit == 0).unwrap_or(text.len());
    PathBuf::from(OsString::from_wide(&text[..end]))
}

/// Appends `arg` so that `CommandLineToArgvW` and the C runtime parse it back unchanged
/// (the rules of "Parsing C++ command-line arguments").
pub(super) fn append_argument(line: &mut Vec<u16>, arg: &OsStr, force_quotes: bool) {
    const BACKSLASH: u16 = b'\\' as u16;
    const QUOTE: u16 = b'"' as u16;

    let needs_quotes = force_quotes
        || arg.is_empty()
        || arg.encode_wide().any(|unit| unit == u16::from(b' ') || unit == u16::from(b'\t'));
    if needs_quotes {
        line.push(QUOTE);
    }
    let mut backslashes = 0usize;
    for unit in arg.encode_wide() {
        if unit == BACKSLASH {
            backslashes += 1;
        } else {
            if unit == QUOTE {
                // 2n+1 backslashes followed by a quote produce n backslashes and a literal
                // quote; n of them are already in `line`.
                line.extend(iter::repeat_n(BACKSLASH, backslashes + 1));
            }
            backslashes = 0;
        }
        line.push(unit);
    }
    if needs_quotes {
        // Backslashes before the closing quote must be doubled.
        line.extend(iter::repeat_n(BACKSLASH, backslashes));
        line.push(QUOTE);
    }
}

/// Builds a Unicode environment block from `inherited` with `overrides` applied. Names are
/// case-insensitive on Windows; entries are sorted by upper-cased name.
fn environment_block(
    inherited: impl Iterator<Item = (OsString, OsString)>,
    overrides: &[(OsString, OsString)],
) -> Vec<u16> {
    let mut variables = BTreeMap::new();
    for (name, value) in inherited.chain(overrides.iter().cloned()) {
        variables.insert(name.to_string_lossy().to_uppercase(), (name, value));
    }
    let mut block = Vec::new();
    for (name, value) in variables.values() {
        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

/// The Windows system directory, NUL-terminated: a working directory that always exists and
/// is never removed, as for services.
fn system_directory() -> io::Result<Vec<u16>> {
    let mut buffer = vec![0u16; MAX_PATH as usize + 1];
    // SAFETY: `buffer` is a writable slice; the function writes at most its length.
    let length = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    if length == 0 || length >= buffer.len() {
        return Err(io::Error::last_os_error());
    }
    buffer.truncate(length + 1);
    Ok(buffer)
}

/// The two handles the new process inherits: `NUL` for standard input and the log file for
/// standard output and standard error.
struct Stdio {
    nul: File,
    log: File,
}

impl Stdio {
    fn open(plan: &Plan) -> Result<Self, SpawnError> {
        let nul = File::open("NUL").map_err(SpawnError::Stdio)?;
        let path = from_wide(&plan.log_file);
        let log = File::options()
            .append(true)
            .create(true)
            .open(&path)
            .map_err(|source| SpawnError::LogFile { path, source })?;
        for file in [&nul, &log] {
            // SAFETY: the handle is open and owned by `file`. Only the handles named in the
            // attribute list of `create` are inherited by the process we start.
            unsafe {
                SetHandleInformation(
                    HANDLE(file.as_raw_handle()),
                    HANDLE_FLAG_INHERIT.0,
                    HANDLE_FLAG_INHERIT,
                )
            }
            .map_err(|error| SpawnError::Stdio(io_error(error)))?;
        }
        Ok(Self { nul, log })
    }
}

/// A process created by [`create`]: suspended, and terminated on drop unless [`resume`]d.
///
/// [`resume`]: Suspended::resume
struct Suspended {
    process: OwnedHandle,
    thread: OwnedHandle,
    pid: u32,
    /// Whether dropping the value must terminate the process.
    armed: bool,
}

impl Suspended {
    fn process(&self) -> HANDLE {
        HANDLE(self.process.as_raw_handle())
    }

    /// Lets the process run and gives up ownership of it. On failure the process is
    /// terminated (by the drop).
    fn resume(mut self) -> io::Result<()> {
        // SAFETY: `thread` is the open handle of the new process's main thread.
        if unsafe { ResumeThread(HANDLE(self.thread.as_raw_handle())) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        self.armed = false;
        Ok(())
    }
}

impl Drop for Suspended {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // The process has not run a single instruction of its program.
        // SAFETY: `process` is an open handle with full access to the process we created.
        if let Err(error) = unsafe { TerminateProcess(self.process(), 1) } {
            tracing::warn!(pid = self.pid, %error, "cannot terminate a suspended process");
        }
    }
}

/// Deletes an initialised attribute list on drop.
struct AttributeListGuard(LPPROC_THREAD_ATTRIBUTE_LIST);

impl Drop for AttributeListGuard {
    fn drop(&mut self) {
        // SAFETY: the list was initialised by `InitializeProcThreadAttributeList` and its
        // storage is still alive (the guard is declared after the storage).
        unsafe { DeleteProcThreadAttributeList(self.0) };
    }
}

/// Calls `CreateProcessW` with the spec §6.7 flags, plus `CREATE_SUSPENDED`. The new process
/// inherits exactly the two handles in `stdio`.
fn create(plan: &Plan, stdio: &Stdio, breakaway: bool) -> Result<Suspended, io::Error> {
    let handles = [HANDLE(stdio.nul.as_raw_handle()), HANDLE(stdio.log.as_raw_handle())];

    let mut size = 0usize;
    // SAFETY: a size query without a buffer. It fails with ERROR_INSUFFICIENT_BUFFER by
    // design, so the result is ignored.
    let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut size) };
    if size == 0 {
        return Err(io::Error::last_os_error());
    }
    // `usize` elements give the opaque list pointer alignment.
    let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
    let list = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
    // SAFETY: `storage` is writable for at least `size` bytes.
    unsafe { InitializeProcThreadAttributeList(Some(list), 1, None, &mut size) }
        .map_err(io_error)?;
    let _list_guard = AttributeListGuard(list);
    // SAFETY: `list` is initialised with room for one attribute. `handles` is a live array of
    // inheritable handles and stays alive until after `CreateProcessW` returns.
    unsafe {
        UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            Some(handles.as_ptr().cast()),
            size_of_val(&handles),
            None,
            None,
        )
    }
    .map_err(io_error)?;

    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = handles[0];
    startup.StartupInfo.hStdOutput = handles[1];
    startup.StartupInfo.hStdError = handles[1];
    startup.lpAttributeList = list;

    let mut flags = DETACHED_PROCESS
        | CREATE_NEW_PROCESS_GROUP
        | CREATE_UNICODE_ENVIRONMENT
        | EXTENDED_STARTUPINFO_PRESENT
        | CREATE_SUSPENDED;
    if breakaway {
        flags |= CREATE_BREAKAWAY_FROM_JOB;
    }

    // `CreateProcessW` may modify the command line in place.
    let mut command_line = plan.command_line.clone();
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: every string is NUL-terminated and the environment block is double-NUL
    // terminated (`Plan::new` builds them so; `Plan::is_well_formed` checks decoded plans).
    // `startup` is a STARTUPINFOEXW, as EXTENDED_STARTUPINFO_PRESENT promises, and its
    // attribute list and handles are alive. `info` is a valid out-pointer.
    unsafe {
        CreateProcessW(
            PCWSTR(plan.program.as_ptr()),
            Some(PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            true,
            flags,
            Some(plan.env_block.as_ptr().cast()),
            PCWSTR(plan.cwd.as_ptr()),
            &startup.StartupInfo,
            &mut info,
        )
    }
    .map_err(io_error)?;
    // SAFETY: on success both handles are open and owned by the caller.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(info.hProcess.0),
            OwnedHandle::from_raw_handle(info.hThread.0),
        )
    };
    Ok(Suspended { process, thread, pid: info.dwProcessId, armed: true })
}

/// Whether the current process is a member of any job.
pub(super) fn current_process_in_job() -> io::Result<bool> {
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle that is always valid.
    in_any_job(unsafe { GetCurrentProcess() })
}

/// Whether the process with this ID is a member of any job.
pub(super) fn pid_in_job(pid: u32) -> io::Result<bool> {
    // SAFETY: no pointers are passed; failure is returned.
    let process =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.map_err(io_error)?;
    // SAFETY: on success the handle is open and owned by this function.
    let process = unsafe { OwnedHandle::from_raw_handle(process.0) };
    in_any_job(HANDLE(process.as_raw_handle()))
}

/// Whether `process` is a member of any job.
fn in_any_job(process: HANDLE) -> io::Result<bool> {
    let mut result = BOOL::default();
    // SAFETY: `process` is a valid process handle or pseudo-handle with query access, and
    // `result` is a valid out-pointer.
    unsafe { IsProcessInJob(process, None, &mut result) }.map_err(io_error)?;
    Ok(result.as_bool())
}

/// Why [`start`] started nothing.
#[derive(Debug)]
pub(super) enum StartFailure {
    /// The OS refused.
    Error(SpawnError),
    /// The process was created, but the `commit` function did not let it run; it was
    /// terminated before it executed anything.
    NotCommitted,
}

/// The method to report for a process that the broker started: `Broker` only when the process
/// really is outside every job (spec §6.7: "never inside a job that the GUI or its launcher
/// could close").
pub(super) fn brokered_method(in_job: bool) -> SpawnMethod {
    if in_job { SpawnMethod::InsideJob } else { SpawnMethod::Broker }
}

/// Starts `plan` so that it survives the closing of every job this process is in, through
/// `helper` if necessary. `None` disables the broker; the broker helper itself passes `None`.
///
/// When this process creates the program itself, `commit` is asked once, with the process
/// still suspended, whether it may run. A refusal terminates it and yields
/// [`StartFailure::NotCommitted`]. The broker helper uses this to honour a cancellation by its
/// launcher; see `broker.rs`.
pub(super) fn start(
    plan: &Plan,
    helper: Option<&BrokerHelper>,
    commit: &dyn Fn(&Outcome) -> bool,
) -> Result<Outcome, StartFailure> {
    let start_error =
        |source| StartFailure::Error(SpawnError::Start { program: plan.program_path(), source });
    let run = |created: Suspended, method: SpawnMethod, in_job: bool| {
        let outcome = Outcome { pid: created.pid, method, in_job };
        if !commit(&outcome) {
            // Dropping `created` terminates the process.
            return Err(StartFailure::NotCommitted);
        }
        created.resume().map_err(start_error)?;
        Ok(outcome)
    };
    let stdio = Stdio::open(plan).map_err(StartFailure::Error)?;

    if !current_process_in_job().map_err(start_error)? {
        // The breakaway flag is part of the spec §6.7 flag set; it has no effect outside a job.
        let created = create(plan, &stdio, true).map_err(start_error)?;
        return run(created, SpawnMethod::NotInJob, false);
    }

    // In a job. Try to break away, but do not let the process run before we know where it is.
    let partial_breakaway = match create(plan, &stdio, true) {
        Ok(created) => {
            // On an error here, dropping `created` terminates the suspended process.
            if !in_any_job(created.process()).map_err(start_error)? {
                return run(created, SpawnMethod::Breakaway, false);
            }
            // It left the inner job(s), but an outer job does not permit breakaway. It has not
            // run yet; end it now rather than keep a suspended process around while the
            // broker works.
            drop(created);
            true
        }
        // The immediate job does not permit breakaway.
        Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED.0.cast_signed()) => false,
        Err(error) => return Err(start_error(error)),
    };

    match helper {
        Some(helper) => match broker::spawn_through_broker(plan, helper) {
            Ok(report) => {
                tracing::debug!(
                    helper_in_job = report.helper_in_job,
                    helper_has_console = report.helper_has_console,
                    helper_method = %report.outcome.method,
                    "the broker helper started the process"
                );
                // Do not take the helper's word for it: look at the process itself. If it is
                // gone already, the helper's report is all there is.
                let pid = report.outcome.pid;
                let in_job = report.outcome.in_job || pid_in_job(pid).unwrap_or(false);
                if in_job {
                    tracing::warn!(pid, "the broker started the process, but it is in a job");
                }
                return Ok(Outcome { pid, method: brokered_method(in_job), in_job });
            }
            Err(error) => {
                tracing::warn!(%error, "detach broker failed; starting inside the launcher's job");
            }
        },
        None => tracing::warn!(
            "the launcher's job forbids breakaway and no broker helper is available; \
             starting inside the job"
        ),
    }

    // Could not escape. Still leave as many jobs as the hierarchy permits.
    let created = create(plan, &stdio, partial_breakaway).map_err(start_error)?;
    run(created, SpawnMethod::InsideJob, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quoted(arg: &str, force: bool) -> String {
        let mut line = Vec::new();
        append_argument(&mut line, OsStr::new(arg), force);
        String::from_utf16(&line).unwrap()
    }

    #[test]
    fn arguments_are_quoted_like_the_c_runtime_expects() {
        assert_eq!(quoted("plain", false), "plain");
        assert_eq!(quoted("plain", true), r#""plain""#);
        assert_eq!(quoted("", false), r#""""#);
        assert_eq!(quoted("two words", false), r#""two words""#);
        assert_eq!(quoted("tab\there", false), "\"tab\there\"");
        assert_eq!(quoted(r#"say "hi""#, false), r#""say \"hi\"""#);
        assert_eq!(quoted(r"C:\dir\", false), r"C:\dir\");
        assert_eq!(quoted(r"C:\my dir\", false), r#""C:\my dir\\""#);
        assert_eq!(quoted(r#"a\\"b"#, false), r#"a\\\\\"b"#);
    }

    #[test]
    fn environment_block_merges_case_insensitively() {
        let inherited =
            vec![("Path".into(), r"C:\bin".into()), ("B".into(), "2".into())].into_iter();
        let overrides = vec![("PATH".into(), r"D:\bin".into()), ("A".into(), "1".into())];
        let block = environment_block(inherited, &overrides);
        let text = String::from_utf16(&block).unwrap();
        assert_eq!(text, "A=1\0B=2\0PATH=D:\\bin\0\0");
    }

    #[test]
    fn empty_environment_block_is_double_terminated() {
        assert_eq!(environment_block(iter::empty(), &[]), vec![0, 0]);
    }

    #[test]
    fn system_directory_is_an_existing_directory() {
        let dir = system_directory().unwrap();
        assert_eq!(dir.last(), Some(&0));
        assert!(from_wide(&dir).is_dir());
    }

    fn cmd_plan(text: &str, log: &std::path::Path) -> Plan {
        let system = std::env::var_os("SystemRoot").expect("SystemRoot");
        let cmd = DetachedCommand {
            program: std::path::Path::new(&system).join("System32").join("cmd.exe"),
            args: vec!["/d".into(), "/c".into(), format!("echo {text}").into()],
            env: Vec::new(),
            cwd: None,
            log_file: log.to_owned(),
        };
        Plan::new(&cmd).unwrap()
    }

    fn wait_for_text(log: &std::path::Path, text: &str) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while std::time::Instant::now() < deadline {
            if std::fs::read_to_string(log).unwrap_or_default().contains(text) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        false
    }

    /// Whether a process with this ID exists and has not exited.
    fn is_running(pid: u32) -> bool {
        use windows::Win32::Foundation::WAIT_TIMEOUT;
        use windows::Win32::System::Threading::{PROCESS_SYNCHRONIZE, WaitForSingleObject};

        // SAFETY: no pointers are passed; failure is handled.
        let Ok(handle) = (unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }) else {
            return false;
        };
        // SAFETY: the handle was just opened and is owned here.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        // SAFETY: `handle` is open with SYNCHRONIZE access.
        unsafe { WaitForSingleObject(HANDLE(handle.as_raw_handle()), 0) == WAIT_TIMEOUT }
    }

    /// A process that is not committed never runs: it is created suspended and terminated.
    #[test]
    fn an_uncommitted_process_never_runs() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("out.log");
        let asked = std::cell::Cell::new(None);
        let result = start(&cmd_plan("must-not-run", &log), None, &|outcome| {
            asked.set(Some(outcome.pid));
            false
        });
        assert!(matches!(result, Err(StartFailure::NotCommitted)), "{result:?}");
        let pid = asked.get().expect("commit was asked");
        // The process is gone...
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while is_running(pid) {
            assert!(std::time::Instant::now() < deadline, "the uncommitted process is alive");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // ...and it wrote nothing.
        assert_eq!(std::fs::read_to_string(&log).unwrap_or_default(), "");
    }

    /// The same plan, committed, runs and writes to its log.
    #[test]
    fn a_committed_process_runs() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("out.log");
        let outcome = start(&cmd_plan("did-run", &log), None, &|_| true).unwrap();
        assert_ne!(outcome.pid, 0);
        assert!(wait_for_text(&log, "did-run"));
    }

    /// Spec §6.7: a daemon that ended up in a job is never reported as brokered.
    #[test]
    fn a_brokered_process_in_a_job_is_reported_as_inside_job() {
        assert_eq!(brokered_method(false), SpawnMethod::Broker);
        assert_eq!(brokered_method(true), SpawnMethod::InsideJob);
        assert!(pid_in_job(std::process::id()).is_ok());
    }

    #[test]
    fn plans_from_commands_are_well_formed() {
        let cmd = DetachedCommand {
            program: std::env::current_exe().unwrap(),
            args: vec!["a b".into(), "".into()],
            env: vec![("X".into(), "y".into())],
            cwd: None,
            log_file: std::env::temp_dir().join("x.log"),
        };
        let plan = Plan::new(&cmd).unwrap();
        assert!(plan.is_well_formed());
        let mut broken = plan.clone();
        broken.cwd.pop();
        assert!(!broken.is_well_formed());
        let mut broken = plan;
        broken.env_block.pop();
        assert!(!broken.is_well_formed());
    }
}
