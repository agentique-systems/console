//! Detached daemon start (spec §6.7 "Start and discovery").
//!
//! "The daemon MUST be detached from the launching GUI on every platform, with standard I/O
//! redirected to its log":
//!
//! * **Windows:** `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB`, and
//!   never inside a job that the launcher could close. When the launcher's job forbids
//!   breakaway, the process is started through a broker that is outside the job: WMI
//!   `Win32_Process.Create` starts a short-lived *broker helper*, which then starts the real
//!   process with the requested standard I/O, environment, and working directory. See
//!   [`broker_helper_main`].
//! * **Linux:** its own session (`setsid`), in a transient systemd user scope
//!   (`systemd-run --user --scope`) when a systemd user manager is available, so that teardown
//!   of the desktop environment's app scope does not kill it.
//! * **macOS:** its own session (`setsid`).
//!
//! On every platform the spawned process reads standard input from the null device, appends
//! standard output and standard error to [`DetachedCommand::log_file`], and does not keep the
//! launcher's console, pipes, or working directory busy.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(windows)]
mod broker;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod win;

/// Set once [`broker_helper_main`] has run in this process and found that it is not a helper.
/// Only then may [`spawn_detached`] start this executable as the broker helper.
static HELPER_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);

/// What to start, detached (spec §6.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedCommand {
    /// The executable. Must be an absolute path: the spawned process does not share the
    /// launcher's working directory, and no `PATH` search is done.
    pub program: PathBuf,
    /// Arguments, without the program name.
    pub args: Vec<OsString>,
    /// Variables added to (or replacing those of) the launcher's environment.
    pub env: Vec<(OsString, OsString)>,
    /// Working directory. `None` selects a neutral directory that is never removed (`/`, or
    /// the Windows system directory), so the launcher's directory stays free.
    pub cwd: Option<PathBuf>,
    /// Standard output and standard error are appended to this file. Its directory must
    /// exist (see [`crate::dirs::Dirs::create_all`]).
    pub log_file: PathBuf,
}

/// How the process was detached from its launcher (spec §6.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpawnMethod {
    /// Windows: the launcher is in a job that allows breakaway; the process was created with
    /// `CREATE_BREAKAWAY_FROM_JOB` and verified to be in no job.
    Breakaway,
    /// Windows: the launcher is in no job; the process was created directly.
    NotInJob,
    /// Windows: the launcher's job forbids breakaway; the process was started by a broker
    /// outside the job (WMI `Win32_Process.Create`).
    Broker,
    /// Windows: the process could not escape. It runs in a job of the launcher and dies when
    /// that job is closed or terminated. The caller should warn the user.
    InsideJob,
    /// Linux and macOS: the process leads its own session (`setsid`).
    Setsid,
    /// Linux: its own session, inside a transient systemd user scope.
    SystemdRun,
}

impl fmt::Display for SpawnMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Breakaway => "breakaway",
            Self::NotInJob => "not-in-job",
            Self::Broker => "broker",
            Self::InsideJob => "inside-job",
            Self::Setsid => "setsid",
            Self::SystemdRun => "systemd-run",
        })
    }
}

/// A process started by [`spawn_detached`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spawned {
    /// The process ID of the detached process itself (not of a broker or helper).
    pub pid: u32,
    /// How it was detached.
    pub method: SpawnMethod,
}

/// The executable that the Windows broker starts outside the launcher's job. It must call
/// [`broker_helper_main`] before doing anything else.
///
/// Program and arguments travel through WMI as one command line, so they must be valid Unicode
/// without control characters; anything else is rejected as [`SpawnError::InvalidCommand`].
/// Spaces and quotes are fine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerHelper {
    /// Absolute path of the helper executable.
    pub program: PathBuf,
    /// Arguments placed before the helper token. Usually empty.
    pub args: Vec<OsString>,
}

/// Why nothing was started.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SpawnError {
    /// The command cannot be expressed on this platform.
    #[error("invalid detached command: {0}")]
    InvalidCommand(&'static str),
    /// The log file could not be opened for appending.
    #[error("cannot open log file {path}: {source}")]
    LogFile {
        /// The log file.
        path: PathBuf,
        /// The OS error.
        #[source]
        source: io::Error,
    },
    /// The null device could not be opened, or a standard handle could not be prepared.
    #[error("cannot prepare standard I/O for the detached process: {0}")]
    Stdio(#[source] io::Error),
    /// The OS refused to start the program.
    #[error("cannot start {program}: {source}")]
    Start {
        /// The program.
        program: PathBuf,
        /// The OS error.
        #[source]
        source: io::Error,
    },
}

/// Starts `cmd` detached from this process (spec §6.7).
///
/// On Windows, a launcher inside a job that forbids breakaway needs the broker helper. This
/// function uses the current executable as the helper, but only if the executable has called
/// [`broker_helper_main`] at startup. Without that it cannot leave such a job, starts the
/// process inside it, and reports [`SpawnMethod::InsideJob`].
pub fn spawn_detached(cmd: &DetachedCommand) -> Result<Spawned, SpawnError> {
    let helper = if HELPER_HOOK_INSTALLED.load(Ordering::Relaxed) {
        std::env::current_exe().ok().map(|program| BrokerHelper { program, args: Vec::new() })
    } else {
        None
    };
    spawn_detached_with(cmd, helper.as_ref())
}

/// Like [`spawn_detached`], with an explicit broker helper for Windows (`None`: no broker).
/// The helper is ignored on other platforms.
///
/// The result always says which method was used; a failed escape is never silent
/// ([`SpawnMethod::InsideJob`], plus a `tracing` warning with the reason).
pub fn spawn_detached_with(
    cmd: &DetachedCommand,
    helper: Option<&BrokerHelper>,
) -> Result<Spawned, SpawnError> {
    validate(cmd)?;
    if let Some(helper) = helper {
        validate_helper(helper)?;
    }
    #[cfg(windows)]
    {
        win::spawn(cmd, helper)
    }
    #[cfg(unix)]
    {
        let _ = helper;
        unix::spawn(cmd)
    }
}

/// The broker helper hook. Call it first thing in `main` of every executable that calls
/// [`spawn_detached`] (and of every executable named in a [`BrokerHelper`]):
///
/// ```no_run
/// if let Some(code) = console_platform::spawn::broker_helper_main() {
///     std::process::exit(code);
/// }
/// ```
///
/// Returns `Some(exit_code)` when this process was started by the Windows broker to start a
/// detached process on behalf of a launcher that cannot leave its job; the work is done by
/// the time the function returns, and the process must exit. Returns `None` in a normal run,
/// and always on Linux and macOS.
///
/// A helper run is recognised by an argument that starts with `console-detach-helper:`.
#[must_use]
pub fn broker_helper_main() -> Option<i32> {
    #[cfg(windows)]
    if let Some(code) = broker::helper_main() {
        return Some(code);
    }
    HELPER_HOOK_INSTALLED.store(true, Ordering::Relaxed);
    None
}

/// Rejects commands that no platform can run faithfully.
fn validate(cmd: &DetachedCommand) -> Result<(), SpawnError> {
    let has_nul = |text: &OsStr| text.as_encoded_bytes().contains(&0);
    if !cmd.program.is_absolute() {
        return Err(SpawnError::InvalidCommand("the program must be an absolute path"));
    }
    if has_nul(cmd.program.as_os_str())
        || cmd.args.iter().any(|arg| has_nul(arg))
        || cmd.cwd.as_ref().is_some_and(|cwd| has_nul(cwd.as_os_str()))
        || has_nul(cmd.log_file.as_os_str())
    {
        return Err(SpawnError::InvalidCommand("a path or argument contains a NUL character"));
    }
    for (name, value) in &cmd.env {
        if name.is_empty() || name.as_encoded_bytes().contains(&b'=') || has_nul(name) {
            return Err(SpawnError::InvalidCommand(
                "an environment variable name is empty or contains '=' or NUL",
            ));
        }
        if has_nul(value) {
            return Err(SpawnError::InvalidCommand(
                "an environment variable value contains a NUL character",
            ));
        }
    }
    Ok(())
}

/// Rejects a broker helper whose command line WMI could truncate or misread: a NUL or another
/// control character (a line break ends the command line early), or text that is not Unicode.
fn validate_helper(helper: &BrokerHelper) -> Result<(), SpawnError> {
    if !helper.program.is_absolute() {
        return Err(SpawnError::InvalidCommand("the broker helper must be an absolute path"));
    }
    let clean =
        |text: &OsStr| text.to_str().is_some_and(|text| !text.chars().any(char::is_control));
    if !clean(helper.program.as_os_str()) || !helper.args.iter().all(|arg| clean(arg)) {
        return Err(SpawnError::InvalidCommand(
            "the broker helper's path or arguments contain control characters or are not Unicode",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command() -> DetachedCommand {
        DetachedCommand {
            program: std::env::current_exe().unwrap(),
            args: vec!["a".into()],
            env: vec![("NAME".into(), "value".into())],
            cwd: None,
            log_file: std::env::temp_dir().join("console-validate.log"),
        }
    }

    #[test]
    fn accepts_a_plain_command() {
        assert!(validate(&command()).is_ok());
    }

    #[test]
    fn rejects_relative_programs() {
        let cmd = DetachedCommand { program: "consoled".into(), ..command() };
        assert!(matches!(validate(&cmd), Err(SpawnError::InvalidCommand(_))));
    }

    #[test]
    fn rejects_nul_and_bad_environment_names() {
        let cmd = DetachedCommand { args: vec!["a\0b".into()], ..command() };
        assert!(matches!(validate(&cmd), Err(SpawnError::InvalidCommand(_))));
        for name in ["", "A=B", "A\0"] {
            let cmd = DetachedCommand { env: vec![(name.into(), "v".into())], ..command() };
            assert!(matches!(validate(&cmd), Err(SpawnError::InvalidCommand(_))), "{name:?}");
        }
        let cmd = DetachedCommand { env: vec![("A".into(), "v\0".into())], ..command() };
        assert!(matches!(validate(&cmd), Err(SpawnError::InvalidCommand(_))));
    }

    #[test]
    fn broker_helpers_are_validated() {
        let exe = std::env::current_exe().unwrap();
        let helper = |args: &[&str]| BrokerHelper {
            program: exe.clone(),
            args: args.iter().map(Into::into).collect(),
        };
        // Spaces, quotes, backslashes, and non-ASCII text are all expressible.
        assert!(validate_helper(&helper(&["two words", "say \"hi\"", "back\\", "ünï"])).is_ok());
        for bad in ["a\0b", "line\nbreak", "carriage\rreturn", "tab\tstop", "bell\u{7}", "\u{7f}"] {
            let result = validate_helper(&helper(&["ok", bad]));
            assert!(matches!(result, Err(SpawnError::InvalidCommand(_))), "{bad:?}");
        }
        let relative = BrokerHelper { program: "helper.exe".into(), args: Vec::new() };
        assert!(matches!(validate_helper(&relative), Err(SpawnError::InvalidCommand(_))));
        let mut path = exe.clone().into_os_string();
        path.push("\n");
        let broken = BrokerHelper { program: path.into(), args: Vec::new() };
        assert!(matches!(validate_helper(&broken), Err(SpawnError::InvalidCommand(_))));

        // And `spawn_detached_with` applies the check before it starts anything.
        let bad = helper(&["line\nbreak"]);
        let result = spawn_detached_with(&command(), Some(&bad));
        assert!(matches!(result, Err(SpawnError::InvalidCommand(_))));
    }

    #[test]
    fn methods_have_distinct_names() {
        let all = [
            SpawnMethod::Breakaway,
            SpawnMethod::NotInJob,
            SpawnMethod::Broker,
            SpawnMethod::InsideJob,
            SpawnMethod::Setsid,
            SpawnMethod::SystemdRun,
        ];
        let names: std::collections::BTreeSet<String> =
            all.iter().map(ToString::to_string).collect();
        assert_eq!(names.len(), all.len());
    }
}
