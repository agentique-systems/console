//! Getting a verified agent running in a distribution (spec §6.10; `console_wsl::install`).
//!
//! [`start_agent`] runs, through `wsl.exe` ([`WslLauncher`]):
//!
//! 1. the **start** (`--exec /bin/sh -c <constant script>`), which streams the installed copy;
//!    the host hashes it itself and answers `go` only for a byte-exact copy, which then runs
//!    through the descriptor it was read from and speaks A-1 ([`Agent::start_verified`]);
//! 2. if the copy is missing or not the agent: the **install** (the binary on standard input;
//!    refused for a directory that is not private), then the start again;
//! 3. after an install, the **cleanup** of older copies, on a thread of its own.
//!
//! Every step is bounded in time and in the output it reads, and [`Cancel`] ends the step in
//! progress. Anything that keeps a verified agent from running is a [`FallbackReason`]: the
//! session then runs `wsl.exe` itself under ConPTY (spec §6.10 "Fallback";
//! `console_wsl::install::fallback_args`).

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use console_wsl::install::{
    cleanup_args, cli_cleanup_args, install_args, install_result, start_args,
};
use console_wsl::protocol::Refusal;
use console_wsl::{AgentBinary, CheckOutcome, FallbackReason, WslTarget};

use super::{Agent, AgentCommand, Cancel, StartError, WslError, no_window};
use crate::PtyError;

/// How long each step may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// The start's verification: the first command may start the distribution's VM, which
    /// takes seconds.
    pub check: Duration,
    /// The install.
    pub install: Duration,
    /// The agent's hello after `go`.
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

/// Why [`start_agent`] gave no agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchError {
    /// The agent cannot be used: the session falls back.
    Fallback(FallbackReason),
    /// The start was cancelled: nothing is started at all.
    Cancelled,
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

/// Runs `command`, writes `stdin` to it, reads and drops its output (keeping the beginning of
/// its standard error for the log), and kills it at `timeout` or when `cancel` is cancelled:
/// its exit code, `None` when killed.
fn run(
    mut command: Command,
    stdin: Option<Vec<u8>>,
    timeout: Duration,
    cancel: &Cancel,
) -> std::io::Result<Option<i32>> {
    let deadline = Instant::now() + timeout;
    let mut child = command.spawn()?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        // A command that exits early closes the pipe: its exit status tells the rest.
        std::thread::Builder::new()
            .name("wsl-stdin".into())
            .spawn(move || drop(pipe.write_all(&bytes)))?;
    }
    for (pipe, log) in [
        (child.stdout.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>), false),
        (child.stderr.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>), true),
    ] {
        let Some(mut pipe) = pipe else { continue };
        std::thread::Builder::new().name("wsl-output".into()).spawn(move || {
            let mut kept = Vec::new();
            let mut buffer = [0u8; 4096];
            while let Ok(read @ 1..) = pipe.read(&mut buffer) {
                if log && kept.len() < 4096 {
                    kept.extend_from_slice(&buffer[..read.min(4096 - kept.len())]);
                }
            }
            if !kept.is_empty() {
                tracing::debug!(stderr = %String::from_utf8_lossy(&kept), "wsl.exe standard error");
            }
        })?;
    }
    Ok(wait(&mut child, deadline, cancel))
}

/// Waits for `child` until `deadline` or a cancel, then kills it: its exit code, `None` when
/// killed.
fn wait(child: &mut Child, deadline: Instant, cancel: &Cancel) -> Option<i32> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) if Instant::now() < deadline && !cancel.is_cancelled() => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Installs `agent`.
fn install(
    launcher: &WslLauncher,
    target: &WslTarget<'_>,
    agent: &AgentBinary,
    timeout: Duration,
    cancel: &Cancel,
) -> Result<(), LaunchError> {
    let args = install_args(target, &agent.file_name())
        .map_err(|_| LaunchError::Fallback(FallbackReason::InstallFailed))?;
    let code = run(launcher.command(&args, true), Some(agent.bytes.clone()), timeout, cancel)
        .map_err(|_| LaunchError::Fallback(FallbackReason::InstallFailed))?;
    if cancel.is_cancelled() {
        return Err(LaunchError::Cancelled);
    }
    install_result(code).map_err(LaunchError::Fallback)?;
    // The command line that ships with the agent goes in by the same install (spec §9.2). The
    // agent runs without it: a failure is logged, and its kernels have no `console`.
    if let Some(cli) = agent.cli() {
        let installed = install_args(target, cli.file_name())
            .map_err(|_| FallbackReason::InstallFailed)
            .and_then(|args| {
                run(launcher.command(&args, true), Some(cli.bytes.clone()), timeout, cancel)
                    .map_err(|_| FallbackReason::InstallFailed)
            })
            .and_then(install_result);
        if cancel.is_cancelled() {
            return Err(LaunchError::Cancelled);
        }
        if let Err(reason) = installed {
            tracing::warn!(reason = reason.as_str(), "the console command line was not installed");
        }
    }
    Ok(())
}

/// Removes older copies of the agent and of the command line, on a thread of its own; its
/// failure is harmless.
fn clean_up(launcher: &WslLauncher, target: &WslTarget<'_>, agent: &AgentBinary) {
    let Ok(args) = cleanup_args(target, &agent.file_name()) else { return };
    let command = launcher.command(&args, false);
    let cli = agent
        .cli()
        .and_then(|cli| cli_cleanup_args(target, cli.file_name()).ok())
        .map(|args| launcher.command(&args, false));
    let started = std::thread::Builder::new().name("wsl-cleanup".into()).spawn(move || {
        let _ = run(command, None, Duration::from_secs(30), &Cancel::new());
        if let Some(cli) = cli {
            let _ = run(cli, None, Duration::from_secs(30), &Cancel::new());
        }
    });
    if let Err(error) = started {
        tracing::debug!(%error, "no thread for the cleanup of older agents");
    }
}

/// Starts the verified agent `agent` in `target`, installing it first if needed (module
/// documentation): a running agent that said hello, or why the session falls back, or that it
/// was cancelled.
pub fn start_agent(
    launcher: &WslLauncher,
    target: &WslTarget<'_>,
    agent: &AgentBinary,
    timeouts: Timeouts,
    cancel: &Cancel,
) -> Result<Agent, LaunchError> {
    let args = start_args(target, &agent.file_name())
        .map_err(|_| LaunchError::Fallback(FallbackReason::CheckFailed))?;
    let command = launcher.agent_command(&args);
    let mut installed = false;
    loop {
        if cancel.is_cancelled() {
            return Err(LaunchError::Cancelled);
        }
        let started =
            Agent::start_verified(&command, agent, timeouts.check, timeouts.hello, cancel);
        let reason = match started {
            Ok(started) => {
                if installed {
                    clean_up(launcher, target, agent);
                }
                return Ok(started);
            }
            Err(_) if cancel.is_cancelled() => return Err(LaunchError::Cancelled),
            Err(StartError::NotVerified(CheckOutcome::Install { .. })) if !installed => {
                install(launcher, target, agent, timeouts.install, cancel)?;
                installed = true;
                continue;
            }
            Err(StartError::NotVerified(outcome)) => match outcome {
                CheckOutcome::Install { .. } => FallbackReason::ChecksumMismatch,
                CheckOutcome::Root => FallbackReason::RootUser,
                CheckOutcome::ArchMismatch => FallbackReason::ArchUnsupported,
                CheckOutcome::NotPrivate => FallbackReason::AgentFileNotPrivate,
                CheckOutcome::Failed | CheckOutcome::Verified { .. } => FallbackReason::CheckFailed,
            },
            Err(StartError::Agent(WslError::Cancelled)) => return Err(LaunchError::Cancelled),
            Err(StartError::Agent(
                WslError::Refused(Refusal::Root) | WslError::WrongUser { found: 0, .. },
            )) => FallbackReason::RootUser,
            Err(StartError::Agent(error)) => {
                tracing::warn!(%error, "the verified agent did not start");
                FallbackReason::LaunchFailed
            }
        };
        return Err(LaunchError::Fallback(reason));
    }
}
