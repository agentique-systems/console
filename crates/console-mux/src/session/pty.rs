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
    /// How many processes the session's containment holds right now, where the platform can
    /// count them (`console_pty::Pty::process_count`): the Job Object's processes on
    /// Windows; elsewhere `Some(0)` for an empty process group and `None` otherwise.
    fn process_count(&self) -> Result<Option<u32>, PtyError>;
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

    fn process_count(&self) -> Result<Option<u32>, PtyError> {
        Pty::process_count(self)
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

/// Whether a spawn failed because the operating system refused to start the program with
/// "access is denied" (`console_pty::PtyError::AccessDenied`). A file's permissions can be
/// the cause, and so can security software that refuses a launch line (ADR-008
/// Amendment B); the error cannot tell them apart, and the session does not guess.
pub fn is_access_denied(error: &PtyError) -> bool {
    matches!(error, PtyError::AccessDenied(_))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_typed_error_is_access_denied() {
        assert!(is_access_denied(&PtyError::AccessDenied("C:\\tools\\shell.exe".into())));
        for error in [
            PtyError::ProgramNotFound("C:\\nowhere\\x.exe".into()),
            PtyError::CwdNotFound("C:\\nowhere".into()),
            PtyError::Closed,
            PtyError::InvalidSize { cols: 0, rows: 0 },
            // Never by what an error's text says, and not for other operations.
            PtyError::BackendUnavailable("cannot load x: Access is denied. (0x80070005)".into()),
            PtyError::Os { op: "openpt", source: io::ErrorKind::PermissionDenied.into() },
        ] {
            assert!(!is_access_denied(&error), "{error}");
        }
    }
}
