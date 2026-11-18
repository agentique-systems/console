//! Error type of the cross-platform PTY adapter.

use std::path::PathBuf;

/// Errors of the PTY adapter (spec §5.3, §6.6). Spawn failures are typed so that the daemon
/// can turn them into a `Failed` session with a useful message (spec §6.2).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PtyError {
    /// The platform's pseudoterminal implementation cannot be used: on Windows, the pinned
    /// ConPTY pair is not installed (spec §5.3 MUST 1). The in-box fallback is never chosen
    /// silently (ADR-111); ask for it with `PtyBackend::os_builtin`.
    #[error("no pseudoterminal backend is available: {0}")]
    BackendUnavailable(String),

    /// The program is not an absolute path. Nothing is searched on `PATH` or resolved against
    /// the current directory (spec §13.2); resolving a program name is the caller's job.
    #[error("the program must be an absolute path: {0}")]
    ProgramNotAbsolute(PathBuf),

    /// The program does not exist or is not a file.
    #[error("program not found: {0}")]
    ProgramNotFound(PathBuf),

    /// The working directory does not exist or is not a directory.
    #[error("working directory not found: {0}")]
    CwdNotFound(PathBuf),

    /// The operating system refused to start the program: "access is denied"
    /// (`ERROR_ACCESS_DENIED` from `CreateProcessW` on Windows; `EACCES` or `EPERM` from
    /// `exec` elsewhere). The file's permissions can be the cause (it is not executable, or a
    /// directory on its path cannot be searched), and so can security software that refuses
    /// the launch; the error cannot tell them apart. Nothing was started.
    #[error("access denied when starting {0}")]
    AccessDenied(PathBuf),

    /// The program is a batch script (`.bat`, `.cmd`). Windows runs those through `cmd.exe`,
    /// whose command-line rules make the standard argument quoting unsafe. Start `cmd.exe`
    /// with the arguments `/d /c <script> <arguments…>` instead: for `cmd.exe` the adapter
    /// quotes the arguments so that nothing in them is read as a command (see
    /// `SpawnSpec::args`). Windows only.
    #[error(
        "{0} is a batch script: start cmd.exe explicitly, with the arguments `/d /c <script> \
         <arguments…>`"
    )]
    BatchScript(PathBuf),

    /// Columns and rows must both be in `1..=32767` (the range every platform accepts).
    #[error("invalid terminal size {cols}x{rows}")]
    InvalidSize {
        /// Requested columns.
        cols: u16,
        /// Requested rows.
        rows: u16,
    },

    /// A spawn argument cannot be passed to the OS (for example, it contains a NUL).
    #[error("invalid spawn argument: {0}")]
    InvalidArgument(&'static str),

    /// The pseudoterminal has been closed (`Pty::terminate` on Windows closes the
    /// pseudoconsole): it can no longer be resized or written to.
    #[error("the pseudoterminal is closed")]
    Closed,

    /// The process is not one of this session's (`Pty::hand_over`): it is not in the
    /// session's containment, or it no longer runs.
    #[error("process {pid} is not part of this session")]
    NotInSession {
        /// The process id that was named.
        pid: u32,
    },

    /// The operation does not exist on this platform.
    #[error("not supported on this platform: {0}")]
    Unsupported(&'static str),

    /// An OS call failed.
    #[error("{op} failed: {source}")]
    Os {
        /// The failing operation.
        op: &'static str,
        /// The OS error.
        #[source]
        source: std::io::Error,
    },

    /// A ConPTY-specific failure (loading the library, creating the pseudoconsole, the Job
    /// Object, or the process). Windows only.
    #[cfg(windows)]
    #[error(transparent)]
    Conpty(crate::conpty::ConptyError),
}

impl PtyError {
    /// Returns a closure that wraps an I/O error with the name of the failing operation.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn os<E: Into<std::io::Error>>(op: &'static str) -> impl FnOnce(E) -> PtyError {
        move |source| PtyError::Os { op, source: source.into() }
    }
}

#[cfg(windows)]
impl From<crate::conpty::ConptyError> for PtyError {
    fn from(error: crate::conpty::ConptyError) -> Self {
        use crate::conpty::ConptyError;
        match error {
            ConptyError::BatchScript(path) => PtyError::BatchScript(path),
            ConptyError::InvalidSize { cols, rows } => PtyError::InvalidSize { cols, rows },
            ConptyError::InvalidArgument(what) => PtyError::InvalidArgument(what),
            ConptyError::Closed => PtyError::Closed,
            other => PtyError::Conpty(other),
        }
    }
}
