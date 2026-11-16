//! Windows implementation of the PTY adapter: a ConPTY session (pinned build by default) in a
//! per-session Job Object (spec §6.6 "Windows native", §11.2, ADR-015).

use std::io::{self, Read, Write};
use std::os::windows::io::{AsHandle, BorrowedHandle};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use console_domain::ExitStatus;

use crate::conpty::{
    ConptyApi, ConptyBuild, ConptyError, ConptySession, InputWriter, KILL_EXIT_CODE, OutputReader,
    SpawnConfig,
};
use crate::error::PtyError;
use crate::inherit::InheritedPipe;
use crate::noise::NoiseFilter;
use crate::pin;
use crate::pty::{PtyBackend, PtySize, SpawnSpec};

/// `STATUS_CONTROL_C_EXIT`: the exit code of a process that Windows ended because of a
/// console control event it did not handle (Ctrl-C, Ctrl-Break, or the console closing).
const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;

/// The numbers reported in `ExitStatus::Signaled` on Windows: those of the POSIX signal that
/// the same domain operation sends (spec §6.6 table).
const SIGHUP: i32 = 1;
const SIGINT: i32 = 2;
const SIGKILL: i32 = 9;

/// `ERROR_FILE_NOT_FOUND`, `ERROR_PATH_NOT_FOUND`, and `ERROR_DIRECTORY` as `HRESULT`s.
const E_FILE_NOT_FOUND: i32 = 0x8007_0002_u32 as i32;
const E_PATH_NOT_FOUND: i32 = 0x8007_0003_u32 as i32;
const E_DIRECTORY: i32 = 0x8007_010B_u32 as i32;
const E_ACCESS_DENIED: i32 = 0x8007_0005_u32 as i32;

pub(crate) fn native_default() -> Result<PtyBackend, PtyError> {
    let Some(files) = pin::for_host() else {
        return Err(PtyError::BackendUnavailable(format!(
            "there is no pinned ConPTY build for the {} architecture",
            std::env::consts::ARCH
        )));
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(install_dir) = exe.parent()
    {
        candidates.push(pin::dir_under(install_dir, files));
    }
    // The developer cache is a per-user directory outside the install directory, so only
    // debug builds may load a DLL from it (spec §13.2 "Windows DLL loading").
    #[cfg(debug_assertions)]
    if let Some(dev_dir) = pin::dev_dir() {
        candidates.push(dev_dir);
    }
    pinned_from(&candidates)
}

/// Loads the pinned pair from the first of `candidates` that holds it. There is no fallback:
/// without the pair this is an error, never the in-box build (spec §5.3 MUST 1, ADR-015).
fn pinned_from(candidates: &[PathBuf]) -> Result<PtyBackend, PtyError> {
    for dir in candidates {
        if dir.join(pin::DLL_NAME).is_file() {
            let api = ConptyApi::load(&ConptyBuild::Pinned { dir: dir.clone() })?;
            return Ok(PtyBackend::Conpty(api));
        }
    }
    let searched: Vec<String> = candidates.iter().map(|dir| dir.display().to_string()).collect();
    Err(PtyError::BackendUnavailable(format!(
        "the pinned ConPTY {} pair ({} + {}) was not found in: {}. Development machines \
         install it with `cargo xtask conpty`",
        pin::VERSION,
        pin::DLL_NAME,
        pin::HOST_NAME,
        searched.join("; ")
    )))
}

pub(crate) fn os_builtin() -> Result<PtyBackend, PtyError> {
    Ok(PtyBackend::Conpty(ConptyApi::load(&ConptyBuild::Inbox)?))
}

pub(crate) fn is_degraded(backend: &PtyBackend) -> bool {
    match backend {
        PtyBackend::Conpty(api) => *api.build() == ConptyBuild::Inbox,
    }
}

pub(crate) fn spawn(
    backend: &PtyBackend,
    spec: &SpawnSpec,
    inherited: &[InheritedPipe],
) -> Result<(Pty, Reader, Writer), PtyError> {
    let PtyBackend::Conpty(api) = backend;
    let cfg = SpawnConfig {
        program: PathBuf::from(&spec.program),
        args: spec.args.clone(),
        cwd: spec.cwd.clone(),
        env: Some(spec.env.clone()),
        cols: spec.size.cols,
        rows: spec.size.rows,
    };
    let handles: Vec<BorrowedHandle<'_>> =
        inherited.iter().map(|pipe| pipe.end.as_handle()).collect();
    let (session, output, input) = ConptySession::spawn_inheriting(api, &cfg, &handles)
        .map_err(|error| spawn_error(error, spec))?;
    Ok((
        Pty {
            session,
            size: Mutex::new(spec.size),
            hangup_sent: AtomicBool::new(false),
            interrupt_sent: AtomicBool::new(false),
        },
        Reader {
            inner: output,
            filter: NoiseFilter::new(api.startup_noise()),
            pending: Vec::new(),
            pending_at: 0,
            ended: false,
        },
        Writer { inner: input },
    ))
}

/// Types the failures of `CreateProcessW` that `Pty::spawn` could not rule out beforehand
/// (the program or the directory vanished in between).
fn spawn_error(error: ConptyError, spec: &SpawnSpec) -> PtyError {
    match &error {
        ConptyError::NotAbsolute { path, .. } => PtyError::ProgramNotAbsolute(path.clone()),
        ConptyError::Os { op: "CreateProcessW", source } => match source.code().0 {
            E_FILE_NOT_FOUND | E_PATH_NOT_FOUND => {
                PtyError::ProgramNotFound(PathBuf::from(&spec.program))
            }
            E_DIRECTORY => PtyError::CwdNotFound(spec.cwd.clone().unwrap_or_default()),
            E_ACCESS_DENIED => PtyError::AccessDenied(PathBuf::from(&spec.program)),
            _ => error.into(),
        },
        _ => error.into(),
    }
}

/// See `crate::Pty`.
#[derive(Debug)]
pub(crate) struct Pty {
    session: ConptySession,
    size: Mutex<PtySize>,
    /// `terminate` was called while the child was still running.
    hangup_sent: AtomicBool,
    /// `interrupt` was called while the child was still running.
    interrupt_sent: AtomicBool,
}

impl Pty {
    pub(crate) fn pid(&self) -> u32 {
        self.session.pid()
    }

    pub(crate) fn size(&self) -> PtySize {
        *self.size.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn resize(&self, size: PtySize) -> Result<(), PtyError> {
        // The lock also orders concurrent resizes, so the stored size is the one in effect.
        let mut current = self.size.lock().unwrap_or_else(PoisonError::into_inner);
        self.session.resize(size.cols, size.rows)?;
        *current = size;
        Ok(())
    }

    pub(crate) fn hand_over(&self, pid: u32, pipe: InheritedPipe) -> Result<String, PtyError> {
        match self.session.hand_over(pid, pipe.end.as_handle()) {
            Ok(value) => Ok(value.to_string()),
            Err(ConptyError::NotInSession { pid }) => Err(PtyError::NotInSession { pid }),
            Err(other) => Err(other.into()),
        }
        // `pipe` is dropped here: the caller's copy closes.
    }

    pub(crate) fn interrupt(&self) -> Result<(), PtyError> {
        if self.session.is_closed() {
            return Err(PtyError::Closed);
        }
        if self.session.try_wait()?.is_none() {
            self.interrupt_sent.store(true, Ordering::SeqCst);
        }
        self.session.write_input(b"\x03").map_err(|source| {
            if source.kind() == io::ErrorKind::BrokenPipe {
                // The console host is gone: there is no terminal to press Ctrl-C in.
                PtyError::Closed
            } else {
                PtyError::Os { op: "writing Ctrl-C to the ConPTY input", source }
            }
        })
    }

    pub(crate) fn terminate(&self) -> Result<(), PtyError> {
        if self.session.try_wait()?.is_none() {
            self.hangup_sent.store(true, Ordering::SeqCst);
        }
        Ok(self.session.close_shared()?)
    }

    pub(crate) fn kill(&self) -> Result<(), PtyError> {
        // No bookkeeping: the job's exit code says by itself that this happened.
        Ok(self.session.kill()?)
    }

    pub(crate) fn process_count(&self) -> Result<Option<u32>, PtyError> {
        Ok(Some(self.session.active_processes()?))
    }

    pub(crate) fn try_wait(&self) -> Result<Option<ExitStatus>, PtyError> {
        Ok(self.session.try_wait()?.map(|code| self.status(code)))
    }

    pub(crate) fn wait(&self, timeout: Duration) -> Result<Option<ExitStatus>, PtyError> {
        Ok(self.session.wait(timeout)?.map(|code| self.status(code)))
    }

    /// Maps a Windows exit code to the domain's status (table on `crate::Pty::try_wait`).
    fn status(&self, code: u32) -> ExitStatus {
        exit_status(
            code,
            self.hangup_sent.load(Ordering::SeqCst),
            self.interrupt_sent.load(Ordering::SeqCst),
        )
    }
}

/// `Signaled` is reported only for what this adapter did to the session: the job's own exit
/// code after a forced end, and the console's "ended by a control event" code after this
/// adapter closed the console or sent Ctrl-C. A program that returns `0xC000013A` on its own,
/// or that the user interrupts by typing Ctrl-C, reports that number as its code.
fn exit_status(code: u32, hangup_sent: bool, interrupt_sent: bool) -> ExitStatus {
    // Exit codes are unsigned on Windows; the domain keeps the same 32 bits.
    let own_code = ExitStatus::Code(code as i32);
    match code {
        // No program returns this by accident (see `KILL_EXIT_CODE`).
        KILL_EXIT_CODE => ExitStatus::Signaled(SIGKILL),
        STATUS_CONTROL_C_EXIT if hangup_sent => ExitStatus::Signaled(SIGHUP),
        STATUS_CONTROL_C_EXIT if interrupt_sent => ExitStatus::Signaled(SIGINT),
        _ => own_code,
    }
}

/// See `crate::PtyReader`.
#[derive(Debug)]
pub(crate) struct Reader {
    inner: OutputReader,
    filter: NoiseFilter,
    /// Output the filter released while classifying the head of the stream, not yet handed
    /// to the caller.
    pending: Vec<u8>,
    pending_at: usize,
    /// The end of the output has been reached; it is reported from now on.
    ended: bool,
}

impl Reader {
    pub(crate) fn take_startup_noise(&mut self) -> Vec<u8> {
        self.filter.take_noise()
    }

    pub(crate) fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.pending_at < self.pending.len() {
                let n = buf.len().min(self.pending.len() - self.pending_at);
                buf[..n].copy_from_slice(&self.pending[self.pending_at..self.pending_at + n]);
                self.pending_at += n;
                return Ok(n);
            }
            if self.ended {
                return Ok(0);
            }
            // `OutputReader` returns zero only at the real end of the output (a console
            // host that has exited), never for a zero-length write of the host; and it fails
            // once the reaper of a dropped session has discarded output.
            let n = self.inner.read(buf)?;
            if self.filter.is_decided() {
                // The steady state: bytes go straight into the caller's buffer.
                self.ended = n == 0;
                return Ok(n);
            }
            self.pending.clear();
            self.pending_at = 0;
            if n == 0 {
                self.ended = true;
                self.filter.finish(&mut self.pending);
            } else {
                self.filter.feed(&buf[..n], &mut self.pending);
            }
            // Go round: hand out what the filter released, report the end, or, if all of
            // this read was start-up noise, read on.
        }
    }
}

/// See `crate::PtyWriter`.
#[derive(Debug)]
pub(crate) struct Writer {
    inner: InputWriter,
}

impl Writer {
    pub(crate) fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spec §5.3 MUST 1: without the pinned pair there is no default backend. The in-box
    /// build is never substituted silently.
    #[test]
    fn without_the_pinned_pair_there_is_no_default_backend() {
        let empty = tempfile::tempdir().expect("tempdir");
        let candidates = [empty.path().join("conpty"), empty.path().to_path_buf()];
        let error = pinned_from(&candidates).expect_err("no pair, no backend");
        let PtyError::BackendUnavailable(message) = &error else {
            panic!("expected BackendUnavailable, got {error:?}");
        };
        assert!(message.contains(pin::VERSION), "{message}");
        assert!(message.contains("cargo xtask conpty"), "{message}");
        assert!(message.contains(&empty.path().display().to_string()), "{message}");
        assert!(matches!(pinned_from(&[]), Err(PtyError::BackendUnavailable(_))));
    }

    /// What `CreateProcessW` refuses with "access is denied" is typed, so that the session
    /// layer does not have to read an error text (WP M1-17 follow-up).
    #[test]
    fn access_denied_from_process_creation_is_typed() {
        use windows::core::{Error, HRESULT};
        let spec = SpawnSpec::new("C:\\somewhere\\shell.exe");
        let failed = |op: &'static str, code: i32| ConptyError::Os {
            op,
            source: Error::from_hresult(HRESULT(code)),
        };
        match spawn_error(failed("CreateProcessW", E_ACCESS_DENIED), &spec) {
            PtyError::AccessDenied(program) => assert_eq!(program, PathBuf::from(&spec.program)),
            other => panic!("{other:?}"),
        }
        // Only for the creation of the process, and only for that code.
        for other in [
            failed("CreatePipe", E_ACCESS_DENIED),
            failed("CreateProcessW", 0x8007_00C1_u32 as i32),
        ] {
            assert!(!matches!(spawn_error(other, &spec), PtyError::AccessDenied(_)));
        }
        assert!(matches!(
            spawn_error(failed("CreateProcessW", E_FILE_NOT_FOUND), &spec),
            PtyError::ProgramNotFound(_)
        ));
    }

    #[test]
    fn exit_codes_map_to_the_domain_status() {
        // A program's own exit codes stay codes, whatever the adapter did meanwhile. Exit
        // code 1 in particular is not a kill (review finding 3 of WP M1-07).
        assert_eq!(exit_status(0, false, false), ExitStatus::Code(0));
        assert_eq!(exit_status(1, true, true), ExitStatus::Code(1));
        assert_eq!(exit_status(7, true, true), ExitStatus::Code(7));
        assert_eq!(exit_status(0xFFFF_FFFF, false, false), ExitStatus::Code(-1));
        // The job's exit code is distinctive, so it alone says "forced end".
        assert_ne!(KILL_EXIT_CODE, 1);
        assert_eq!(exit_status(KILL_EXIT_CODE, false, false), ExitStatus::Signaled(9));
        // The control-event code is a signal only if this adapter sent the event.
        assert_eq!(
            exit_status(STATUS_CONTROL_C_EXIT, false, false),
            ExitStatus::Code(STATUS_CONTROL_C_EXIT as i32),
            "a self-exit with this code is not a signal from the adapter"
        );
        assert_eq!(exit_status(STATUS_CONTROL_C_EXIT, false, true), ExitStatus::Signaled(2));
        assert_eq!(exit_status(STATUS_CONTROL_C_EXIT, true, false), ExitStatus::Signaled(1));
        // Closing the console is the later and stronger of the two.
        assert_eq!(exit_status(STATUS_CONTROL_C_EXIT, true, true), ExitStatus::Signaled(1));
    }
}
