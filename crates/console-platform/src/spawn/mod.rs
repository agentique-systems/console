//! Detached daemon start (spec §6.8 "Start and discovery").
//!
//! "The daemon is detached from whoever started it":
//!
//! * **Windows:** `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB`,
//!   "never inside a job the GUI or its launcher could close". When a job of the launcher
//!   forbids breakaway, nothing is started and the start fails with
//!   [`SpawnError::BreakawayRefused`]. Console never starts a process through WMI or any other
//!   broker outside the job (spec §6.8, §12.3).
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

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod win;

/// What to start, detached (spec §6.8).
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

/// How the process was detached from its launcher (spec §6.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpawnMethod {
    /// Windows: the launcher is in a job that allows breakaway; the process was created with
    /// `CREATE_BREAKAWAY_FROM_JOB` and verified to be in no job.
    Breakaway,
    /// Windows: the launcher is in no job; the process was created directly.
    NotInJob,
    /// Windows: a process that runs in a job of its launcher and dies when that job is
    /// closed. [`spawn_detached`] never reports it: a start that cannot leave such a job fails
    /// with [`SpawnError::BreakawayRefused`] instead.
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
            Self::InsideJob => "inside-job",
            Self::Setsid => "setsid",
            Self::SystemdRun => "systemd-run",
        })
    }
}

/// A process started by [`spawn_detached`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spawned {
    /// The process ID of the detached process.
    pub pid: u32,
    /// How it was detached.
    pub method: SpawnMethod,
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
    /// Windows: this process is inside a job object that forbids breakaway, here or further
    /// out, so the program could only run inside that job and would die when the job is
    /// closed (spec §6.8: "never inside a job the GUI or its launcher could close"). Nothing
    /// was started: a process created to try the breakaway was ended before it ran.
    #[error(
        "cannot start {program} detached: this process is inside a job object that forbids \
         breakaway, and the program would end when that job is closed"
    )]
    BreakawayRefused {
        /// The program.
        program: PathBuf,
    },
}

/// Starts `cmd` detached from this process (spec §6.8).
///
/// The result always says which method was used. On Windows a launcher inside a job that
/// forbids breakaway gets [`SpawnError::BreakawayRefused`], never a process that dies with the
/// job.
pub fn spawn_detached(cmd: &DetachedCommand) -> Result<Spawned, SpawnError> {
    validate(cmd)?;
    #[cfg(windows)]
    {
        win::spawn(cmd)
    }
    #[cfg(unix)]
    {
        unix::spawn(cmd)
    }
}

/// Always `None`: no process is ever started as a helper of a detached start, so the caller
/// carries on with its own `main`.
#[must_use]
pub fn broker_helper_main() -> Option<i32> {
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
    fn methods_have_distinct_names() {
        let all = [
            SpawnMethod::Breakaway,
            SpawnMethod::NotInJob,
            SpawnMethod::InsideJob,
            SpawnMethod::Setsid,
            SpawnMethod::SystemdRun,
        ];
        let names: std::collections::BTreeSet<String> =
            all.iter().map(ToString::to_string).collect();
        assert_eq!(names.len(), all.len());
    }

    /// Spec §6.8: the refusal names the program and says why, so a caller can surface it.
    #[test]
    fn a_refused_breakaway_says_what_and_why() {
        let error = SpawnError::BreakawayRefused { program: command().program };
        let text = error.to_string();
        assert!(text.contains(&command().program.display().to_string()), "{text}");
        assert!(text.contains("forbids breakaway"), "{text}");
    }
}
