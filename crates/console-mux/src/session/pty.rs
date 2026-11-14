//! The seam between a session and its pseudoterminal (spec §5.3, §6.6).
//!
//! A session needs four things from a pseudoterminal: a blocking read side, a blocking write
//! side, the control operations of spec §6.6 (`resize`, `terminate`, `kill`), and a blocking
//! wait for the child. [`PtyHost`] starts one; [`NativePty`] is the real one
//! (`console_pty::Pty`), and tests script their own to make ordering, backpressure, and the
//! security-software fallback deterministic.

use std::io::{self, Read, Write};
use std::sync::Arc;
use std::time::Duration;

use console_domain::ExitStatus;
use console_pty::{Pty, PtyBackend, PtyError, PtyReader, PtySize, SpawnSpec};

/// Starts pseudoterminal sessions. One host serves every session of a daemon.
pub trait PtyHost: Send + Sync + 'static {
    /// Starts `spec.program` in a new pseudoterminal. A failed spawn leaves nothing running.
    fn spawn(&self, spec: &SpawnSpec) -> Result<SpawnedPty, PtyError>;
}

/// A started pseudoterminal session, in the three parts the session's threads take.
pub struct SpawnedPty {
    /// The control side, shared by the session worker and the thread that waits for the
    /// child. Dropping the last reference is a forced end (see `console_pty::Pty`).
    pub control: Arc<dyn PtyControl>,
    /// Everything the terminal's programs write. `Ok(0)` is the end of the output, final.
    /// Transport noise (the console host's start-up sequence) never comes out of it.
    pub reader: Box<dyn Read + Send>,
    /// Keyboard input and terminal replies.
    pub writer: Box<dyn Write + Send>,
}

impl std::fmt::Debug for SpawnedPty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpawnedPty").field("pid", &self.control.pid()).finish_non_exhaustive()
    }
}

/// The control operations of a pseudoterminal session (spec §6.6: the domain exposes only
/// `interrupt`, `terminate`, and `kill`; interrupt is a byte on the input).
///
/// The contract is that of `console_pty::Pty`: no operation implies another, none blocks but
/// [`wait`](Self::wait), and [`kill`](Self::kill) ends the child.
pub trait PtyControl: Send + Sync + 'static {
    /// Process id of the child.
    fn pid(&self) -> u32;
    /// Changes the terminal size.
    fn resize(&self, size: PtySize) -> Result<(), PtyError>;
    /// Graceful end, and the way to end the output stream once the child has exited.
    fn terminate(&self) -> Result<(), PtyError>;
    /// Forced end of the child and everything it started.
    fn kill(&self) -> Result<(), PtyError>;
    /// Blocks up to `timeout` for the child to end; `None` if it is still running.
    fn wait(&self, timeout: Duration) -> Result<Option<ExitStatus>, PtyError>;
}

impl PtyControl for Pty {
    fn pid(&self) -> u32 {
        Pty::pid(self)
    }

    fn resize(&self, size: PtySize) -> Result<(), PtyError> {
        Pty::resize(self, size)
    }

    fn terminate(&self) -> Result<(), PtyError> {
        Pty::terminate(self)
    }

    fn kill(&self) -> Result<(), PtyError> {
        Pty::kill(self)
    }

    fn wait(&self, timeout: Duration) -> Result<Option<ExitStatus>, PtyError> {
        Pty::wait(self, timeout)
    }
}

/// The platform's pseudoterminal (`console_pty`): the pinned ConPTY with a Job Object per
/// session on Windows, a POSIX pseudoterminal elsewhere (spec §5.3, §6.6, ADR-015).
#[derive(Debug, Clone)]
pub struct NativePty {
    backend: PtyBackend,
}

impl NativePty {
    /// A host that starts sessions on `backend`.
    pub fn new(backend: PtyBackend) -> NativePty {
        NativePty { backend }
    }

    /// The backend Console uses for native sessions (`PtyBackend::native_default`). Fails on
    /// Windows when the pinned ConPTY pair is not installed; the in-box one is never chosen
    /// silently (ADR-015).
    pub fn native_default() -> Result<NativePty, PtyError> {
        PtyBackend::native_default().map(NativePty::new)
    }
}

impl PtyHost for NativePty {
    fn spawn(&self, spec: &SpawnSpec) -> Result<SpawnedPty, PtyError> {
        let (pty, reader, writer) = Pty::spawn(&self.backend, spec)?;
        Ok(SpawnedPty {
            control: Arc::new(pty),
            reader: Box::new(NoiseFree(reader)),
            writer: Box::new(writer),
        })
    }
}

/// A [`PtyReader`] whose transport noise is thrown away: it must never reach the block layer
/// (spec §5.3 "ConPTY caveat" MUST 3), and nothing else has a use for it.
struct NoiseFree(PtyReader);

impl Read for NoiseFree {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.0.read(buf);
        // Known once the first read has returned, handed out once, empty afterwards.
        let noise = self.0.take_startup_noise();
        if !noise.is_empty() {
            tracing::trace!(len = noise.len(), "pty start-up noise discarded");
        }
        read
    }
}

/// How the text of a ConPTY error starts when process creation failed (`console_pty` shows
/// `"<call> failed: <OS error>"`).
const CREATE_PROCESS_FAILED: &str = "CreateProcessW failed";

/// The Win32 error "access is denied" as the HRESULT that ends the text of that error.
const ACCESS_DENIED_HRESULT: &str = "(0x80070005)";

/// Whether a spawn failed because the operating system refused to create the process:
/// "access is denied" (`ERROR_ACCESS_DENIED` on Windows, `EACCES`/`EPERM` elsewhere). That is
/// how security software refuses a launch line it does not like (ADR-008 Amendment B).
///
/// `console_pty` has no typed variant for it yet (contract change request of WP M1-17), so
/// this looks at the error's sources: an [`io::Error`] of kind `PermissionDenied`, or, for
/// the ConPTY error whose type this crate cannot name, the failing call and the HRESULT in
/// its text, neither of which depends on the system language.
pub fn refused_by_os(error: &PtyError) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        if let Some(io) = current.downcast_ref::<io::Error>()
            && io.kind() == io::ErrorKind::PermissionDenied
        {
            return true;
        }
        source = current.source();
    }
    let text = error.to_string();
    text.starts_with(CREATE_PROCESS_FAILED) && text.ends_with(ACCESS_DENIED_HRESULT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_access_denied_io_error_is_a_refusal() {
        let denied = PtyError::Os {
            op: "CreateProcessW",
            source: io::Error::from(io::ErrorKind::PermissionDenied),
        };
        assert!(refused_by_os(&denied));
    }

    #[test]
    fn other_spawn_errors_are_not_refusals() {
        for error in [
            PtyError::ProgramNotFound("C:\\nowhere\\x.exe".into()),
            PtyError::CwdNotFound("C:\\nowhere".into()),
            PtyError::Closed,
            PtyError::InvalidSize { cols: 0, rows: 0 },
            PtyError::BackendUnavailable("not installed".into()),
            PtyError::Os { op: "openpt", source: io::Error::from(io::ErrorKind::NotFound) },
            // Access denied while loading the library is not a refused launch line.
            PtyError::BackendUnavailable(format!("cannot load x: denied {ACCESS_DENIED_HRESULT}")),
            // Another failure of process creation.
            PtyError::Os { op: "CreateProcessW", source: io::Error::other("(0x800700C1)") },
        ] {
            assert!(!refused_by_os(&error), "{error}");
        }
    }

    #[test]
    fn the_text_of_a_conpty_refusal_is_recognised() {
        // `PtyError::Os` shows "<op> failed: <source>", which is the shape of the ConPTY error
        // this crate cannot construct ("CreateProcessW failed: Access is denied. (0x80070005)").
        let conpty_shaped = PtyError::Os {
            op: "CreateProcessW",
            source: io::Error::other(format!("Access is denied. {ACCESS_DENIED_HRESULT}")),
        };
        assert_eq!(
            conpty_shaped.to_string(),
            "CreateProcessW failed: Access is denied. (0x80070005)"
        );
        assert!(refused_by_os(&conpty_shaped));
    }
}
