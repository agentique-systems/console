//! Connecting, and starting the daemon on demand (spec §6.8 "Start and discovery").
//!
//! "Exactly one daemon runs per user per release channel ... The GUI, the CLI, or a session
//! host that lost its daemon starts one on demand; a lock ... prevents races."
//!
//! The lock is the daemon's own instance lock, not one the clients take: every client that
//! finds no endpoint starts a daemon, and of those daemons exactly one acquires the lock and
//! serves. The others exit at once (exit code 3, no error). The clients simply keep trying to
//! connect, with a short backoff, until the winner's endpoint is there.

use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant};

use console_platform::dirs::Dirs;
use console_platform::ipc::{IpcError, blocking};
use console_platform::spawn::{DetachedCommand, Spawned, spawn_detached};
use console_protocol::Channel;

use crate::client::Client;
use crate::error::ClientError;
use crate::options::{Autostart, ClientOptions};

/// The daemon executable's file name without the platform's suffix.
pub const DAEMON_PROGRAM_NAME: &str = "consoled";

/// File in the channel's log directory that receives the standard output and standard error
/// of a daemon started by a client (spec §10.1 "Logs"). The daemon's own log is
/// `consoled.log` next to it.
pub const DAEMON_STDIO_LOG: &str = "consoled.stdio.log";

/// First delay between two connection attempts while the daemon is starting. It doubles up to
/// [`RETRY_MAX`].
const RETRY_MIN: Duration = Duration::from_millis(5);
/// Longest delay between two connection attempts.
const RETRY_MAX: Duration = Duration::from_millis(100);
/// When the endpoint is still absent this long after a daemon was started, another one is
/// started. That covers the daemon that was just exiting (idle or stopped) and still held
/// the instance lock when ours looked at it.
const RESTART_AFTER: Duration = Duration::from_secs(3);

/// Starts the daemon for `channel`, detached from this process (spec §6.8).
fn start_daemon(
    channel: &Channel,
    daemon_program: &Path,
    data_dir: Option<&Path>,
    daemon_args: &[OsString],
) -> Result<Spawned, ClientError> {
    let io = |error| ClientError::Ipc(IpcError::Io(error));
    let mut args: Vec<OsString> = vec!["--channel".into(), channel.as_str().into()];
    let dirs = match data_dir {
        Some(root) => {
            // The daemon does not share this process's working directory.
            let root = std::path::absolute(root).map_err(io)?;
            args.push("--data-dir".into());
            args.push(root.clone().into_os_string());
            Dirs::under_root(&root, channel)
        }
        None => Dirs::for_channel(channel)?,
    };
    args.extend(daemon_args.iter().cloned());
    // The log directory must exist before the daemon's standard I/O can be redirected there.
    dirs.create_all()?;

    let command = DetachedCommand {
        program: daemon_program.to_path_buf(),
        args,
        env: Vec::new(),
        cwd: None,
        log_file: dirs.logs.join(DAEMON_STDIO_LOG),
    };
    let spawned = spawn_detached(&command)?;
    tracing::info!(pid = spawned.pid, method = %spawned.method, %channel, "started the daemon");
    Ok(spawned)
}

/// Whether a transport error means that the daemon closed the connection (or its endpoint
/// with the connection still waiting in it), rather than a failure on this side.
fn peer_went_away(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        error.kind(),
        ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::NotConnected
    )
}

/// The instant `timeout` from now. A timeout too long to be represented as an instant
/// (`Duration::MAX`) means "no limit in practice", not a panic.
fn deadline_after(timeout: Duration) -> Instant {
    const FAR: Duration = Duration::from_secs(10 * 365 * 24 * 3600);
    let now = Instant::now();
    now.checked_add(timeout).unwrap_or(now + FAR)
}

impl Client {
    /// Connects to the channel's daemon, starting it first if that is allowed and no daemon
    /// is there, then performs the handshake (spec §6.8, §7.2).
    ///
    /// * [`ClientError::NotRunning`] — no daemon, and [`Autostart::Never`]. Returned at once.
    /// * [`ClientError::Spawn`] — no daemon, and starting one detached failed; on Windows
    ///   `SpawnError::BreakawayRefused` when a job of this process forbids breakaway (spec
    ///   §6.8). Returned at once.
    /// * [`ClientError::ConnectTimeout`] — the daemon did not become reachable in
    ///   [`ClientOptions::connect_timeout`].
    /// * [`ClientError::Remote`] — the daemon refused the handshake, for example with
    ///   `INCOMPATIBLE_VERSION`, or the connection, with `QUOTA_EXCEEDED` at its connection
    ///   limit. Returned at once; the connection is not tried again.
    ///
    /// Any number of processes and threads may call this at the same moment: exactly one
    /// daemon ends up serving the channel, and every caller is connected to it.
    ///
    /// A daemon that closes the connection before it acknowledged the handshake (it was exiting
    /// idle or stopping when the connection met it, also while the connection still waited at
    /// its endpoint) is not an error: the endpoint is looked for again, so the caller is served
    /// by the next daemon, started here if that is allowed (spec §6.8, §7.5).
    pub fn connect(options: &ClientOptions) -> Result<Client, ClientError> {
        let deadline = deadline_after(options.connect_timeout);
        let mut started: Option<(Spawned, Instant)> = None;
        let mut delay = RETRY_MIN;
        loop {
            match blocking::connect(&options.channel) {
                Ok(stream) => {
                    let spawned = started.map(|(spawned, _)| spawned);
                    match Client::establish(stream, options, deadline, spawned) {
                        // The daemon closed the connection without an answer: it was on its
                        // way out (idle exit or stop). Look again; its endpoint disappears.
                        Err(ClientError::Disconnected) => {}
                        result => return result,
                    }
                }
                // The same, met earlier: the daemon closed its endpoint while this connection
                // waited there to be accepted, and the system reset it (Linux reports that as
                // the connect's own error). Look again.
                Err(IpcError::Io(error)) if peer_went_away(&error) => {}
                Err(IpcError::NotRunning) => match &options.autostart {
                    Autostart::Never => return Err(ClientError::NotRunning),
                    Autostart::IfAbsent { daemon_program, data_dir, daemon_args } => {
                        let due = started.is_none_or(|(_, at)| at.elapsed() >= RESTART_AFTER);
                        if due {
                            let spawned = start_daemon(
                                &options.channel,
                                daemon_program,
                                data_dir.as_deref(),
                                daemon_args,
                            )?;
                            started = Some((spawned, Instant::now()));
                        }
                    }
                },
                Err(error) => return Err(error.into()),
            }

            let now = Instant::now();
            if now >= deadline {
                return Err(ClientError::ConnectTimeout(options.connect_timeout));
            }
            std::thread::sleep(delay.min(deadline - now));
            delay = (delay * 2).min(RETRY_MAX);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{options, unique_channel};

    #[test]
    fn a_connect_timeout_too_long_to_represent_is_not_a_panic() {
        let mut options = options(&unique_channel("forever"));
        options.connect_timeout = Duration::MAX;
        let result = Client::connect(&options);
        assert!(matches!(result, Err(ClientError::NotRunning)), "{result:?}");
        assert!(deadline_after(Duration::MAX) > Instant::now() + Duration::from_secs(3600));
        assert!(deadline_after(Duration::ZERO) <= Instant::now());
    }

    /// A connection the daemon reset or closed is looked for again; anything else that fails
    /// on the way to the endpoint ends the connect.
    #[test]
    fn only_a_vanished_peer_is_looked_for_again() {
        use std::io::{Error, ErrorKind};
        for kind in [
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionAborted,
            ErrorKind::BrokenPipe,
            ErrorKind::NotConnected,
        ] {
            assert!(peer_went_away(&Error::from(kind)), "{kind:?}");
        }
        for kind in [ErrorKind::PermissionDenied, ErrorKind::NotFound, ErrorKind::Other] {
            assert!(!peer_went_away(&Error::from(kind)), "{kind:?}");
        }
    }

    #[test]
    fn without_a_daemon_and_without_autostart_connect_fails_at_once() {
        let begun = Instant::now();
        let result = Client::connect(&options(&unique_channel("absent")));
        assert!(matches!(result, Err(ClientError::NotRunning)), "{result:?}");
        assert!(begun.elapsed() < Duration::from_secs(5), "it must not wait for a daemon");
    }

    /// A daemon program that cannot be started is reported at once, not after the connect
    /// timeout. (Starting a real daemon is tested with the `consoled` binary, in its package.)
    #[test]
    fn a_daemon_program_that_cannot_be_started_is_a_spawn_error() {
        let dir = tempfile::tempdir().unwrap();
        // The runtime directory under the data directory needs a private parent (ADR-019).
        let root = dir.path().join("root");
        console_platform::fs::create_private_dir_all(&root).unwrap();
        let missing = dir.path().join("no-such-daemon-program");
        for program in [std::path::PathBuf::from("relative-consoled"), missing] {
            let mut options = options(&unique_channel("nospawn"));
            options.autostart = Autostart::IfAbsent {
                daemon_program: program.clone(),
                data_dir: Some(root.clone()),
                daemon_args: Vec::new(),
            };
            let begun = Instant::now();
            let result = Client::connect(&options);
            assert!(matches!(result, Err(ClientError::Spawn(_))), "{program:?}: {result:?}");
            assert!(begun.elapsed() < options.connect_timeout, "{program:?}");
        }
    }
}
