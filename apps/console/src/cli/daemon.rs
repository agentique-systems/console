//! `console daemon status|stop` (spec §6.1, §6.8, F-044): what the channel's daemon is, and how
//! to stop it. Neither starts a daemon.
//!
//! `stop` asks the daemon to stop (`stop_daemon`); it never kills it. While kernel sessions run
//! the daemon refuses, because it never ends a kernel without an explicit choice (spec §3.10);
//! `stop --force` is that choice, and lists the kernel sessions that end. The command returns
//! once that daemon is gone: its endpoint answers no more, or another daemon process answers
//! there (an open window starts one when its daemon ends; the instance ID tells them apart).

use std::time::{Duration, Instant};

use console_protocol::common::ErrorCode;

use super::{Failure, Global, NOT_RUNNING, connect, connect_within, plain};

/// How long `stop` waits for the daemon to be gone: longer than a daemon takes to close its
/// connections and end its kernel sessions.
const STOP_WAIT: Duration = Duration::from_secs(45);

/// How long one look at the endpoint waits while `stop` waits: a closing daemon may accept a
/// connection and answer late, or not at all.
const LOOK_TIMEOUT: Duration = Duration::from_secs(2);

/// A `console daemon` command.
#[derive(Debug, Clone, PartialEq, Eq, clap::Subcommand)]
pub enum DaemonCommand {
    /// Show whether the channel's daemon runs: its version, build, uptime, clients, and kernel
    /// sessions.
    Status,
    /// Stop the channel's daemon. It refuses while kernel sessions run, unless --force.
    Stop {
        /// End the running kernel sessions with it.
        #[arg(long)]
        force: bool,
    },
}

/// Runs `command`.
///
/// # Errors
///
/// A [`Failure`] with its exit status.
pub fn run(global: &Global, command: &DaemonCommand) -> Result<(), Failure> {
    match command {
        DaemonCommand::Status => status(global),
        DaemonCommand::Stop { force } => stop(global, *force),
    }
}

/// A duration as `1h 2m 3s`.
#[must_use]
pub fn uptime(ms: u64) -> String {
    let seconds = ms / 1000;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    match (hours, minutes) {
        (0, 0) => format!("{seconds}s"),
        (0, _) => format!("{minutes}m {seconds}s"),
        _ => format!("{hours}h {minutes}m {seconds}s"),
    }
}

fn status(global: &Global) -> Result<(), Failure> {
    let client = match connect(global) {
        Ok(client) => client,
        Err(failure) => {
            if failure.code == super::NOT_RUNNING {
                println!("Daemon: not running (channel {})", global.channel);
            }
            return Err(failure);
        }
    };
    let status = client
        .daemon_status()
        .map_err(|error| Failure::client("daemon status", &error, &global.channel))?;
    let instance: String = status.instance_id.iter().map(|byte| format!("{byte:02x}")).collect();
    let build = if status.build.is_empty() {
        "none (not run from a build directory)".to_owned()
    } else {
        plain(&status.build, 64)
    };
    println!("Daemon: running");
    println!("Channel: {}", plain(&status.channel, 64));
    println!("Version: {}", plain(&status.daemon_version, 64));
    println!("Build: {build}");
    println!("Instance: {instance}");
    println!("Uptime: {}", uptime(status.uptime_ms));
    println!("Clients: {} (this one included)", status.clients);
    println!("Kernel sessions: {}", status.kernel_sessions);
    Ok(())
}

fn stop(global: &Global, force: bool) -> Result<(), Failure> {
    let client = connect(global)?;
    let instance = client.daemon().instance;
    let stopping = match client.stop_daemon(force) {
        Ok(stopping) => stopping,
        Err(error) if error.code() == Some(ErrorCode::Busy) => {
            let live = client.daemon_status().map(|status| status.kernel_sessions).unwrap_or(0);
            return Err(Failure::new(format!(
                "the daemon has {live} running kernel session(s) and ends none of them unless \
                 asked: `console daemon stop --force` ends them"
            )));
        }
        Err(error) => return Err(Failure::client("daemon stop", &error, &global.channel)),
    };
    drop(client);
    if !stopping.ending_kernels.is_empty() {
        println!("Ending {} kernel session(s).", stopping.ending_kernels.len());
    }
    let deadline = Instant::now() + STOP_WAIT;
    loop {
        match connect_within(global, LOOK_TIMEOUT) {
            Err(failure) if failure.code == NOT_RUNNING => break,
            Ok(other) if other.daemon().instance != instance => {
                println!("Daemon stopped (channel {}).", global.channel);
                println!(
                    "Another daemon runs now: an open window started it (console daemon status)."
                );
                return Ok(());
            }
            // A daemon that is closing may still answer, or refuse the connection.
            Ok(_) | Err(_) => {}
        }
        if Instant::now() >= deadline {
            return Err(Failure::new(format!(
                "the daemon was asked to stop but still runs after {} s",
                STOP_WAIT.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    println!("Daemon stopped (channel {}).", global.channel);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_uptime_is_hours_minutes_and_seconds() {
        assert_eq!(uptime(999), "0s");
        assert_eq!(uptime(61_000), "1m 1s");
        assert_eq!(uptime(3_600_000 + 2_000), "1h 0m 2s");
    }
}
