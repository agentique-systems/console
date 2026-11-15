//! Error type of the ConPTY wrapper.

use std::path::PathBuf;

/// Errors of the ConPTY wrapper (spec §5.3, §6.6, §13.2).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConptyError {
    /// A path that must be absolute is not (spec §13.2: nothing is resolved through the
    /// current directory or `PATH`).
    #[error("{what} must be an absolute path: {path}")]
    NotAbsolute {
        /// What the path names.
        what: &'static str,
        /// The offending path.
        path: PathBuf,
    },

    /// `conpty.dll` is not in the pinned directory.
    #[error("pinned ConPTY library not found: {0}")]
    DllMissing(PathBuf),

    /// `OpenConsole.exe` is not beside `conpty.dll`. The library would silently start the
    /// in-box `conhost.exe` instead, which changes behaviour (spec §5.3), so this is an error.
    #[error(
        "console host not found beside conpty.dll: {0} (refusing to fall back to in-box conhost)"
    )]
    HostMissing(PathBuf),

    /// The library could not be loaded.
    #[error("cannot load {path}: {source}")]
    Load {
        /// The library path.
        path: PathBuf,
        /// The OS error.
        source: windows::core::Error,
    },

    /// The loaded module lacks a required export.
    #[error("{module} does not export {name}")]
    MissingExport {
        /// The module that was searched.
        module: PathBuf,
        /// The export name.
        name: &'static str,
    },

    /// The OS loaded a different file than the one requested.
    #[error("loaded module {actual} is not the requested {expected}")]
    ModuleMismatch {
        /// The requested library path.
        expected: PathBuf,
        /// The path the loaded module reports.
        actual: PathBuf,
    },

    /// Columns and rows must both be in `1..=32767`.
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

    /// The program is a batch script (`.bat` or `.cmd`). Windows runs those through `cmd.exe`,
    /// which parses its command line with rules of its own: arguments quoted for the standard
    /// argument parser can be re-interpreted there as further commands. Start
    /// `cmd.exe /d /c <script> <arguments…>` instead: when the program is `cmd.exe`, the
    /// arguments after `/c` or `/k` are quoted for `cmd.exe` (spec §6.6 "Launch Spec").
    #[error(
        "{0} is a batch script: start cmd.exe explicitly, with the arguments `/d /c <script> \
         <arguments…>`"
    )]
    BatchScript(PathBuf),

    /// An OS call failed.
    #[error("{op} failed: {source}")]
    Os {
        /// The failing call.
        op: &'static str,
        /// The OS error.
        source: windows::core::Error,
    },

    /// The pseudoconsole has been closed (or is closing); it can no longer be resized.
    #[error("the pseudoconsole is closed")]
    Closed,

    /// The process is not in the session's Job Object (`ConptySession::hand_over`).
    #[error("process {pid} is not in this session's job")]
    NotInSession {
        /// The process id that was named.
        pid: u32,
    },

    /// The helper thread that runs `ClosePseudoConsole` could not be started.
    #[error("cannot start the ConPTY close thread: {0}")]
    Thread(#[source] std::io::Error),
}

impl ConptyError {
    /// Returns a closure that wraps an OS error with the name of the failing call.
    pub(crate) fn os(op: &'static str) -> impl FnOnce(windows::core::Error) -> ConptyError {
        move |source| ConptyError::Os { op, source }
    }
}
