//! Getting a verified agent running in a distribution (spec §6.10; `console_wsl::install`).
//!
//! [`start_agent`] runs, through `wsl.exe` ([`WslLauncher`]):
//!
//! 1. the **check** (`--exec /bin/sh -c <constant script>`), whose output the host hashes
//!    itself ([`CheckReader`]);
//! 2. if the copy is missing or not byte for byte the agent: the **install** (the binary on
//!    standard input), then the check again;
//! 3. the **start**: `wsl.exe --distribution <name> --exec <agent path>` with A-1 on its
//!    standard streams ([`Agent::start`]);
//! 4. after an install, the **cleanup** of older copies, on a thread of its own.
//!
//! Every step is bounded in time and in the output it reads. Anything that keeps a verified
//! agent from running is a [`FallbackReason`]: the session then runs `wsl.exe` itself under
//! ConPTY (spec §6.10 "Fallback"; `console_wsl::install::fallback_args`).

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use console_wsl::install::{
    MAX_HOME, agent_path, check_args, cleanup_args, install_args, install_result, start_args,
};
use console_wsl::{AgentBinary, CheckOutcome, CheckReader, FallbackReason, WslTarget};

use super::{Agent, AgentCommand, WslError, no_window};
use crate::PtyError;

/// How long each step may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// The check: the first command may start the distribution's VM, which takes seconds.
    pub check: Duration,
    /// The install.
    pub install: Duration,
    /// The agent's hello.
    pub hello: Duration,
}

impl Default for Timeouts {
    fn default() -> Timeouts {
        Timeouts {
            check: Duration::from_secs(60),
            install: Duration::from_secs(30),
            hello: Duration::from_secs(30),
        }
    }
}

/// The program that runs commands in a distribution, and its environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslLauncher {
    /// Absolute path of `wsl.exe` (in tests, a stand-in that takes the same arguments).
    pub program: PathBuf,
    /// The **complete** environment of every command (the Windows login environment); `WSL_UTF8=1`
    /// is added, so that `wsl.exe` writes its own messages as UTF-8.
    pub env: Vec<(OsString, OsString)>,
}

impl WslLauncher {
    /// `wsl.exe` in the Windows system directory, as the operating system reports it: never a
    /// name searched on `PATH`, never a path from an environment variable. Fails with
    /// [`PtyError::BackendUnavailable`] when it is not installed, and on other platforms.
    pub fn system(env: Vec<(OsString, OsString)>) -> Result<WslLauncher, PtyError> {
        let program = system_wsl_exe()?;
        if program.is_file() {
            Ok(WslLauncher { program, env })
        } else {
            Err(PtyError::BackendUnavailable(format!("{} is not installed", program.display())))
        }
    }

    fn environment(&self) -> Vec<(OsString, OsString)> {
        let mut env: Vec<(OsString, OsString)> = self
            .env
            .iter()
            .filter(|(name, _)| !name.eq_ignore_ascii_case("WSL_UTF8"))
            .cloned()
            .collect();
        env.push(("WSL_UTF8".into(), "1".into()));
        env
    }

    /// The command that runs `wsl.exe` with `args`.
    #[must_use]
    pub fn agent_command(&self, args: &[String]) -> AgentCommand {
        AgentCommand {
            program: self.program.clone(),
            args: args.iter().map(OsString::from).collect(),
            env: self.environment(),
        }
    }

    fn command(&self, args: &[String], stdin: bool) -> Command {
        let mut command = Command::new(&self.program);
        command.args(args).env_clear().envs(self.environment());
        command.stdin(if stdin { Stdio::piped() } else { Stdio::null() });
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        no_window(&mut command);
        command
    }
}

#[cfg(windows)]
fn system_wsl_exe() -> Result<PathBuf, PtyError> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buffer = vec![0u16; 1024];
    // SAFETY: the buffer is valid for its whole length, which the call is told.
    let length = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    if length == 0 || length >= buffer.len() {
        return Err(PtyError::BackendUnavailable("no Windows system directory".into()));
    }
    let dir = PathBuf::from(OsString::from_wide(&buffer[..length]));
    Ok(dir.join("wsl.exe"))
}

#[cfg(not(windows))]
fn system_wsl_exe() -> Result<PathBuf, PtyError> {
    Err(PtyError::BackendUnavailable("WSL2 kernels run on a Windows host".into()))
}

/// A finished command: its exit status (`None`: killed at its deadline) and what it wrote.
struct Ran {
    code: Option<i32>,
}

/// Runs `command`, writes `stdin` to it, feeds its output to `output` until that returns
/// `false` or `limit` bytes were read (then the pipe is closed, and a command that goes on
/// writing ends), and kills it at `timeout`.
fn run(
    mut command: Command,
    stdin: Option<Vec<u8>>,
    limit: u64,
    timeout: Duration,
    mut output: impl FnMut(&[u8]) -> bool + Send,
) -> std::io::Result<Ran> {
    let deadline = Instant::now() + timeout;
    let mut child = command.spawn()?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        // A command that exits early closes the pipe: its exit status tells the rest.
        std::thread::Builder::new()
            .name("wsl-stdin".into())
            .spawn(move || drop(pipe.write_all(&bytes)))?;
    }
    if let Some(stderr) = child.stderr.take() {
        std::thread::Builder::new().name("wsl-stderr".into()).spawn(move || {
            let mut kept = Vec::new();
            let _ = stderr.take(4096).read_to_end(&mut kept);
            if !kept.is_empty() {
                tracing::debug!(stderr = %String::from_utf8_lossy(&kept), "wsl.exe standard error");
            }
        })?;
    }
    let stdout = child.stdout.take();
    let code = std::thread::scope(|scope| {
        let reader = stdout.map(|stdout| {
            scope.spawn(|| {
                let mut stdout = stdout.take(limit);
                let mut buffer = vec![0u8; 64 * 1024];
                while let Ok(read @ 1..) = stdout.read(&mut buffer) {
                    if !output(&buffer[..read]) {
                        break;
                    }
                }
            })
        });
        let code = wait(&mut child, deadline);
        if let Some(reader) = reader {
            let _ = reader.join();
        }
        code
    });
    Ok(Ran { code })
}

/// Waits for `child` until `deadline`, then kills it: its exit code, `None` when killed.
fn wait(child: &mut Child, deadline: Instant) -> Option<i32> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Runs the check of `agent` and decides.
fn check(
    launcher: &WslLauncher,
    target: &WslTarget<'_>,
    agent: &AgentBinary,
    timeout: Duration,
) -> CheckOutcome {
    let Ok(args) = check_args(target, &agent.file_name()) else { return CheckOutcome::Failed };
    let mut reader = CheckReader::new(agent);
    // The header lines, the size line, the file, and one byte more to see trailing data.
    let limit = (agent.bytes.len() + 2 * MAX_HOME + 256) as u64;
    let feed = |bytes: &[u8]| {
        reader.feed(bytes);
        reader.wants_more()
    };
    match run(launcher.command(&args, false), None, limit, timeout, feed) {
        Ok(ran) => reader.finish(ran.code),
        Err(error) => {
            tracing::info!(%error, "wsl.exe could not be started");
            CheckOutcome::Failed
        }
    }
}

/// Installs `agent`.
fn install(
    launcher: &WslLauncher,
    target: &WslTarget<'_>,
    agent: &AgentBinary,
    timeout: Duration,
) -> Result<(), FallbackReason> {
    let args =
        install_args(target, &agent.file_name()).map_err(|_| FallbackReason::InstallFailed)?;
    let ran =
        run(launcher.command(&args, true), Some(agent.bytes.clone()), 4096, timeout, |_| true)
            .map_err(|_| FallbackReason::InstallFailed)?;
    install_result(ran.code)
}

/// Removes older copies of the agent, on a thread of its own; its failure is harmless.
fn clean_up(launcher: &WslLauncher, target: &WslTarget<'_>, agent: &AgentBinary) {
    let Ok(args) = cleanup_args(target, &agent.file_name()) else { return };
    let command = launcher.command(&args, false);
    let started = std::thread::Builder::new().name("wsl-cleanup".into()).spawn(move || {
        let _ = run(command, None, 4096, Duration::from_secs(30), |_| true);
    });
    if let Err(error) = started {
        tracing::debug!(%error, "no thread for the cleanup of older agents");
    }
}

/// Checks, installs if needed, and starts the agent `agent` in `target` (module
/// documentation): a running agent that said hello, or why the session falls back.
pub fn start_agent(
    launcher: &WslLauncher,
    target: &WslTarget<'_>,
    agent: &AgentBinary,
    timeouts: Timeouts,
) -> Result<Agent, FallbackReason> {
    let mut installed = false;
    let home = loop {
        match check(launcher, target, agent, timeouts.check) {
            CheckOutcome::Verified { home } => break home,
            CheckOutcome::Install { .. } if !installed => {
                install(launcher, target, agent, timeouts.install)?;
                installed = true;
            }
            CheckOutcome::Install { .. } => return Err(FallbackReason::ChecksumMismatch),
            CheckOutcome::Root => return Err(FallbackReason::RootUser),
            CheckOutcome::ArchMismatch => return Err(FallbackReason::ArchUnsupported),
            CheckOutcome::Failed => return Err(FallbackReason::CheckFailed),
        }
    };
    // Between the check and the start the file is not locked (ADR-116).
    let args =
        start_args(target, &home, &agent.file_name()).map_err(|_| FallbackReason::CheckFailed)?;
    tracing::debug!(
        agent = %agent_path(&home, &agent.file_name()),
        installed,
        "starting the verified agent"
    );
    match Agent::start(&launcher.agent_command(&args), timeouts.hello) {
        Ok(started) => {
            if installed {
                clean_up(launcher, target, agent);
            }
            Ok(started)
        }
        Err(WslError::Refused(console_wsl::protocol::Refusal::Root)) => {
            Err(FallbackReason::RootUser)
        }
        Err(error) => {
            tracing::warn!(%error, "the verified agent did not start");
            Err(FallbackReason::LaunchFailed)
        }
    }
}
