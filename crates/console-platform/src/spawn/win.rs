//! Windows: detached process creation and job escape (spec §6.8 "Start and discovery", §19.2
//! Spike H, §20 risk "Daemon killed by launcher job teardown on Windows").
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
//! When the child cannot leave every job, nothing runs: the start fails with
//! [`SpawnError::BreakawayRefused`]. There is no fallback (spec §6.8, §12.3).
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

use windows::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT};
use windows::Win32::Foundation::{MAX_PATH, SetHandleInformation};
use windows::Win32::System::JobObjects::{
    IsProcessInJob, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    QueryInformationJobObject,
};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED,
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
    UpdateProcThreadAttribute,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use super::{DetachedCommand, SpawnError, SpawnMethod, Spawned};
use crate::dirs::win::{io_error, wide};

/// `CreateProcessW` accepts at most 32,767 characters, including the terminator.
const MAX_COMMAND_LINE: usize = 32_767;

/// Everything `CreateProcessW` needs, already in UTF-16.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Plan {
    /// Application path, NUL-terminated.
    program: Vec<u16>,
    /// Quoted command line, NUL-terminated.
    command_line: Vec<u16>,
    /// Environment block: `NAME=value\0` entries followed by a final `\0`.
    env_block: Vec<u16>,
    /// Working directory, NUL-terminated.
    cwd: Vec<u16>,
    /// Log file path, NUL-terminated.
    log_file: Vec<u16>,
}

/// Entry point for [`super::spawn_detached`].
pub(super) fn spawn(cmd: &DetachedCommand) -> Result<Spawned, SpawnError> {
    let spawned = start(&Plan::new(cmd)?)?;
    tracing::debug!(pid = spawned.pid, method = %spawned.method, "started detached process");
    Ok(spawned)
}

impl Plan {
    fn new(cmd: &DetachedCommand) -> Result<Self, SpawnError> {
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
}

/// A NUL-terminated UTF-16 string as a path.
fn from_wide(text: &[u16]) -> PathBuf {
    let end = text.iter().position(|&unit| unit == 0).unwrap_or(text.len());
    PathBuf::from(OsString::from_wide(&text[..end]))
}

/// Appends `arg` so that `CommandLineToArgvW` and the C runtime parse it back unchanged
/// (the rules of "Parsing C++ command-line arguments").
fn append_argument(line: &mut Vec<u16>, arg: &OsStr, force_quotes: bool) {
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

/// Calls `CreateProcessW` with the spec §6.8 flags, plus `CREATE_SUSPENDED`. The new process
/// inherits exactly the two handles in `stdio`.
///
/// `breakaway` adds `CREATE_BREAKAWAY_FROM_JOB`. Every start passes `true` (the spec §6.8 flag
/// set); `false` leaves the process in this process's jobs, where it can run under any test
/// runner, which is how the unit tests check what a created process receives.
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
    // terminated (`Plan::new` builds them so). `startup` is a STARTUPINFOEXW, as
    // EXTENDED_STARTUPINFO_PRESENT promises, and its attribute list and handles are alive.
    // `info` is a valid out-pointer.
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
fn current_process_in_job() -> io::Result<bool> {
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle that is always valid.
    in_any_job(unsafe { GetCurrentProcess() })
}

/// Whether `process` is a member of any job.
fn in_any_job(process: HANDLE) -> io::Result<bool> {
    let mut result = BOOL::default();
    // SAFETY: `process` is a valid process handle or pseudo-handle with query access, and
    // `result` is a valid out-pointer.
    unsafe { IsProcessInJob(process, None, &mut result) }.map_err(io_error)?;
    Ok(result.as_bool())
}

/// Whether the job this process is immediately in lets its children break away. Only
/// meaningful while this process is in a job.
fn immediate_job_allows_breakaway() -> io::Result<bool> {
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // SAFETY: no job handle means the job of the calling process (its immediate job when jobs
    // are nested); `info` is writable for the size passed.
    unsafe {
        QueryInformationJobObject(
            None,
            JobObjectExtendedLimitInformation,
            (&raw mut info).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            None,
        )
    }
    .map_err(io_error)?;
    let breakaway = JOB_OBJECT_LIMIT_BREAKAWAY_OK.0 | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK.0;
    Ok(info.BasicLimitInformation.LimitFlags.0 & breakaway != 0)
}

/// Starts `plan` outside every job this process is in, or starts nothing (spec §6.8: "never
/// inside a job the GUI or its launcher could close").
///
/// A refusal by a job is known before anything is attempted, or seen on a suspended process
/// that never runs. Every error of an attempt itself, `ERROR_ACCESS_DENIED` included, is
/// [`SpawnError::Start`] with the OS error, so a refusal by security software is never
/// mistaken for a job's (spec §12.3).
fn start(plan: &Plan) -> Result<Spawned, SpawnError> {
    let program = plan.program_path();
    let start_error = |source: io::Error| {
        tracing::warn!(program = %program.display(), error = %source, "cannot start a detached process");
        SpawnError::Start { program: program.clone(), source }
    };
    let refused = |outer_job: bool| {
        tracing::debug!(outer_job, "a job of this process forbids breakaway; nothing runs");
        SpawnError::BreakawayRefused { program: program.clone() }
    };
    let run = |created: Suspended, method: SpawnMethod| {
        let pid = created.pid;
        created.resume().map_err(start_error)?;
        Ok(Spawned { pid, method })
    };
    let stdio = Stdio::open(plan)?;

    if !current_process_in_job().map_err(start_error)? {
        // The breakaway flag is part of the spec §6.8 flag set; it has no effect outside a job.
        let created = create(plan, &stdio, true).map_err(start_error)?;
        return run(created, SpawnMethod::NotInJob);
    }
    // In a job. If that job forbids breakaway, an attempt could only fail.
    if !immediate_job_allows_breakaway().map_err(start_error)? {
        return Err(refused(false));
    }
    // Break away, but do not let the process run before we know where it is.
    let created = create(plan, &stdio, true).map_err(start_error)?;
    // On an error here, dropping `created` terminates the suspended process.
    if !in_any_job(created.process()).map_err(start_error)? {
        return run(created, SpawnMethod::Breakaway);
    }
    // It left the inner job(s), but an outer job does not permit breakaway. It has not run;
    // dropping `created` terminates it.
    drop(created);
    Err(refused(true))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::{Duration, Instant};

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

    fn cmd_plan(text: &str, log: &Path) -> Plan {
        let system = std::env::var_os("SystemRoot").expect("SystemRoot");
        let cmd = DetachedCommand {
            program: Path::new(&system).join("System32").join("cmd.exe"),
            args: vec!["/d".into(), "/c".into(), format!("echo {text}").into()],
            env: Vec::new(),
            cwd: None,
            log_file: log.to_owned(),
        };
        Plan::new(&cmd).unwrap()
    }

    fn wait_for_text(log: &Path, text: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if std::fs::read_to_string(log).unwrap_or_default().contains(text) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// Spec §6.8: the process runs outside every job, or nothing runs. Inside a job that
    /// forbids breakaway (cargo's kill-on-close job around every test it runs) the start is
    /// refused, and the process created to try the breakaway never executes: its log stays
    /// empty, where `cmd /c echo` would have written within milliseconds.
    #[test]
    fn a_start_runs_outside_every_job_or_nothing_runs() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("out.log");
        match start(&cmd_plan("did-run", &log)) {
            Ok(spawned) => {
                assert!(
                    matches!(spawned.method, SpawnMethod::NotInJob | SpawnMethod::Breakaway),
                    "{spawned:?}"
                );
                assert_ne!(spawned.pid, 0);
                assert!(wait_for_text(&log, "did-run"));
            }
            Err(SpawnError::BreakawayRefused { program }) => {
                assert!(current_process_in_job().unwrap(), "refused outside every job");
                assert!(program.ends_with("cmd.exe"), "{}", program.display());
                std::thread::sleep(Duration::from_millis(500));
                assert_eq!(std::fs::read_to_string(&log).unwrap_or_default(), "");
                println!(
                    "SKIP: a_start_runs_outside_every_job_or_nothing_runs: a job of this test \
                     process forbids breakaway, so the start was refused and nothing ran; the \
                     half where the process runs needs a test process outside such a job"
                );
            }
            Err(error) => panic!("unexpected error: {error:?}"),
        }
    }

    /// What `create` hands the new process, shown by running it: the command line, the
    /// environment block (an inherited variable and an override), standard output and standard
    /// error into the log, standard input from `NUL`, and no inheritable handle outside the
    /// handle list. Without breakaway the process stays in this process's jobs, so it runs
    /// under any test runner; it exits by itself at once.
    #[test]
    fn a_created_process_gets_its_command_line_environment_and_standard_io_only() {
        use windows::Win32::Foundation::ERROR_BROKEN_PIPE;
        use windows::Win32::System::Pipes::PeekNamedPipe;

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("out.log");
        let system = std::env::var_os("SystemRoot").expect("SystemRoot");
        let script = "echo args-arrived& echo override=%CONSOLE_PLATFORM_CREATE_TEST%& \
                      echo root=%SystemRoot%& echo to-stderr 1>&2& set /p line=& \
                      if errorlevel 1 echo stdin-eof";
        let cmd = DetachedCommand {
            program: Path::new(&system).join("System32").join("cmd.exe"),
            args: vec!["/d".into(), "/c".into(), script.into()],
            env: vec![("CONSOLE_PLATFORM_CREATE_TEST".into(), "from-override".into())],
            cwd: None,
            log_file: log.clone(),
        };
        let plan = Plan::new(&cmd).unwrap();
        let stdio = Stdio::open(&plan).unwrap();

        // An inheritable handle that is not in the handle list: the write end of a pipe.
        let (reader, writer) = std::io::pipe().unwrap();
        // SAFETY: the handle is open and owned by `writer`.
        unsafe {
            SetHandleInformation(
                HANDLE(writer.as_raw_handle()),
                HANDLE_FLAG_INHERIT.0,
                HANDLE_FLAG_INHERIT,
            )
        }
        .unwrap();

        let created = create(&plan, &stdio, false).unwrap();
        // The process exists (suspended). Once this end is closed the pipe has no writer left,
        // unless the process inherited one.
        drop(writer);
        let mut available = 0u32;
        // SAFETY: `reader` is an open pipe handle; no buffer is passed, and `available` is a
        // valid out-pointer.
        let peek = unsafe {
            PeekNamedPipe(
                HANDLE(reader.as_raw_handle()),
                None,
                0,
                None,
                Some(&raw mut available),
                None,
            )
        };
        let error = peek.expect_err("the process inherited a handle outside its handle list");
        assert_eq!(io_error(error).raw_os_error(), Some(ERROR_BROKEN_PIPE.0.cast_signed()));
        created.resume().unwrap();

        assert!(
            wait_for_text(&log, "stdin-eof"),
            "{}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );
        let text = std::fs::read_to_string(&log).unwrap();
        let root = format!("root={}", system.to_string_lossy());
        for line in ["args-arrived", "override=from-override", root.as_str(), "to-stderr"] {
            assert!(text.lines().any(|seen| seen.trim() == line), "{line:?} not in:\n{text}");
        }
    }

    /// The invariants `CreateProcessW` relies on (see the SAFETY comment in [`create`]).
    fn well_formed(plan: &Plan) -> bool {
        let terminated =
            |text: &[u16]| text.last() == Some(&0) && !text[..text.len() - 1].contains(&0);
        terminated(&plan.program)
            && terminated(&plan.command_line)
            && plan.command_line.len() <= MAX_COMMAND_LINE
            && terminated(&plan.cwd)
            && terminated(&plan.log_file)
            && plan.env_block.ends_with(&[0, 0])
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
        assert!(well_formed(&plan));
        let mut broken = plan.clone();
        broken.cwd.pop();
        assert!(!well_formed(&broken));
        let mut broken = plan;
        broken.env_block.pop();
        assert!(!well_formed(&broken));
    }
}
