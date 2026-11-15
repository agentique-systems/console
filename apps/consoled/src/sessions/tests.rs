//! A scripted pseudoterminal for the hub-level tests: no process is ever started.
//!
//! [`EchoPty`] behaves like a terminal with a trivial shell behind it: input is echoed, a
//! carriage return is echoed as a line break, and three lines are commands:
//!
//! * `exit` ends the "shell" with code 0;
//! * `flood <n>` prints `n` numbered lines;
//! * `secret` prints a fixed secret string (for the log test).
//!
//! `terminate` ends it with code 0 and `kill` with code 1, at once.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use console_domain::ExitStatus;
use console_mux::session::{
    LoginEnvSource, PtyControl, PtyHost, RuntimeOptions, ShellAuth, SpawnedPty,
};
use console_platform::procenv::{EnvBlock, EnvError, NameCase};
use console_pty::{PtyError, PtySize, SpawnSpec};

use super::{SessionSettings, Sessions};

/// What the scripted shell prints for the line `secret`.
pub(crate) const SECRET: &str = "s3cr3t-Pa55w0rd-do-not-log";

#[derive(Debug, Default)]
struct State {
    out: VecDeque<u8>,
    line: Vec<u8>,
    exit: Option<ExitStatus>,
    size: Option<PtySize>,
}

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn end(&self, status: ExitStatus) {
        let mut state = self.state();
        if state.exit.is_none() {
            state.exit = Some(status);
        }
        drop(state);
        self.changed.notify_all();
    }
}

struct EchoReader(Arc<Shared>);

impl Read for EchoReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut state = self.0.state();
        loop {
            if !state.out.is_empty() {
                let n = buf.len().min(state.out.len());
                for (slot, byte) in buf.iter_mut().zip(state.out.drain(..n)) {
                    *slot = byte;
                }
                return Ok(n);
            }
            if state.exit.is_some() {
                return Ok(0);
            }
            state = self.0.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

struct EchoWriter(Arc<Shared>);

impl Write for EchoWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut state = self.0.state();
        if state.exit.is_some() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let mut exit = false;
        for byte in bytes {
            if *byte == b'\r' {
                state.out.extend(b"\r\n");
                let line = String::from_utf8_lossy(&std::mem::take(&mut state.line)).into_owned();
                if line == "exit" {
                    exit = true;
                } else if line == "secret" {
                    state.out.extend(format!("{SECRET}\r\n").as_bytes());
                } else if let Some(n) = line.strip_prefix("flood ") {
                    let n: usize = n.parse().unwrap_or(0);
                    for i in 0..n {
                        state
                            .out
                            .extend(format!("flood line {i:08} {}\r\n", "x".repeat(60)).as_bytes());
                    }
                }
            } else {
                state.line.push(*byte);
                state.out.push_back(*byte);
            }
        }
        drop(state);
        self.0.changed.notify_all();
        if exit {
            self.0.end(ExitStatus::Code(0));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct EchoControl {
    shared: Arc<Shared>,
    pid: u32,
}

impl PtyControl for EchoControl {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn resize(&self, size: PtySize) -> Result<(), PtyError> {
        self.shared.state().size = Some(size);
        Ok(())
    }

    fn terminate(&self) -> Result<(), PtyError> {
        self.shared.end(ExitStatus::Code(0));
        Ok(())
    }

    fn kill(&self) -> Result<(), PtyError> {
        self.shared.end(ExitStatus::Code(1));
        Ok(())
    }

    fn wait(&self, timeout: Duration) -> Result<Option<ExitStatus>, PtyError> {
        // A wait without end is asked for as a very long timeout.
        let deadline = Instant::now().checked_add(timeout);
        let mut state = self.shared.state();
        loop {
            if let Some(status) = state.exit {
                return Ok(Some(status));
            }
            let left = deadline.map_or(Duration::from_secs(3600), |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });
            if left.is_zero() {
                return Ok(None);
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn process_count(&self) -> Result<Option<u32>, PtyError> {
        Ok(Some(u32::from(self.shared.state().exit.is_none())))
    }
}

/// The scripted pseudoterminal host.
#[derive(Debug, Default)]
pub(crate) struct EchoPty {
    next_pid: AtomicU32,
    spawned: AtomicU32,
}

impl EchoPty {
    /// How many programs were "started".
    pub(crate) fn spawned(&self) -> u32 {
        self.spawned.load(Ordering::SeqCst)
    }
}

impl PtyHost for EchoPty {
    fn spawn(&self, _spec: &SpawnSpec) -> Result<SpawnedPty, PtyError> {
        self.spawned.fetch_add(1, Ordering::SeqCst);
        let shared = Arc::new(Shared::default());
        let pid = 50_000 + self.next_pid.fetch_add(1, Ordering::SeqCst);
        Ok(SpawnedPty {
            control: Arc::new(EchoControl { shared: Arc::clone(&shared), pid }),
            reader: Box::new(EchoReader(Arc::clone(&shared))),
            writer: Box::new(EchoWriter(shared)),
        })
    }
}

/// An empty login environment: nothing is started that would read it.
struct NoEnv;

impl LoginEnvSource for NoEnv {
    fn current(&self) -> Result<EnvBlock, EnvError> {
        Ok(EnvBlock::new(NameCase::NATIVE))
    }
}

/// Sessions over [`EchoPty`] with the default settings, and the host.
pub(crate) fn echo_sessions(settings: SessionSettings) -> (Sessions, Arc<EchoPty>) {
    let pty = Arc::new(EchoPty::default());
    let mut options = RuntimeOptions::new(
        Arc::clone(&pty) as Arc<dyn PtyHost>,
        Arc::new(NoEnv),
        Arc::new(ShellAuth),
    );
    options.parse_permits = 1;
    (Sessions::new(options, settings), pty)
}

/// Settings whose integration directory is never written (the scripted shell has no
/// integration).
pub(crate) fn test_settings() -> SessionSettings {
    let mut settings = SessionSettings::new(std::env::temp_dir().join("consoled-test-unused"));
    // Short, so that a test's forced end does not wait long.
    settings.limits.terminate_grace = Duration::from_millis(500);
    settings.limits.drain_grace = Duration::from_millis(500);
    settings
}

/// Sessions over [`EchoPty`]: what the hub tests that need no session use.
pub(crate) fn test_sessions() -> Sessions {
    echo_sessions(test_settings()).0
}

/// A program that exists, for launch specs of the scripted shell.
pub(crate) fn program() -> String {
    std::env::current_exe()
        .map(PathBuf::into_os_string)
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}
