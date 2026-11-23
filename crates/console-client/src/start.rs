//! Connecting, and starting the daemon on demand (spec §6.8 "Start and discovery").
//!
//! "Exactly one daemon runs per user per release channel ... The GUI, the CLI, or a session
//! host that lost its daemon starts one on demand; a lock ... prevents races."
//!
//! The lock is the daemon's own instance lock, not one the clients take: every client that
//! finds no endpoint starts a daemon, and of those daemons exactly one acquires the lock and
//! serves. The others exit at once (exit code 3, no error). The clients simply keep trying to
//! connect, with a short backoff, until the winner's endpoint is there.
//!
//! **The newest build** (spec §6.8, client.md "Hand-over"): a client that runs from a build
//! directory starts the daemon of the newest build of its channel installed beside its own,
//! ordered by (installed, name), never simply its own build's ([`newest_daemon_program`]). So a
//! client of an older build that reconnects first after a hand-over still starts the newer
//! daemon, and an upgrade cannot be undone by whoever happens to connect first.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use console_platform::builds::{self, Build};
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

/// The daemon program to start for `channel` instead of `daemon_program` (see the module
/// documentation): when `daemon_program` is in a build directory, the program of the same name
/// in the newest build of `channel` installed in the same root, ordered by (installed, name);
/// otherwise (a cargo target directory, a test's program), when the root is not the user's
/// own ([`builds::is_trusted_root`]), or when the root holds no build of `channel` with that
/// program, `daemon_program` itself. Directories that cannot be read are passed over.
#[must_use]
pub fn newest_daemon_program(daemon_program: &Path, channel: &Channel) -> PathBuf {
    let own = || daemon_program.to_path_buf();
    let (Some(dir), Some(name)) = (daemon_program.parent(), daemon_program.file_name()) else {
        return own();
    };
    let Ok(Some(build)) = Build::at(dir) else { return own() };
    if !builds::is_trusted_root(build.root()) {
        tracing::warn!(
            root = %build.root().display(),
            "the install root is not the user's own: only this build's daemon is started"
        );
        return own();
    }
    let Ok(entries) = std::fs::read_dir(build.root()) else { return own() };
    let mut newest: Option<Build> = None;
    for entry in entries.flatten() {
        let Ok(Some(candidate)) = Build::at(&entry.path()) else { continue };
        if candidate.channel() != channel || !candidate.dir().join(name).is_file() {
            continue;
        }
        if newest.as_ref().is_none_or(|newest| newest.is_older_than(&candidate)) {
            newest = Some(candidate);
        }
    }
    newest.map_or_else(own, |newest| newest.dir().join(name))
}

/// Starts the daemon for `channel`, detached from this process (spec §6.8): the newest
/// installed build's ([`newest_daemon_program`]).
fn start_daemon(
    channel: &Channel,
    daemon_program: &Path,
    data_dir: Option<&Path>,
    daemon_args: &[OsString],
) -> Result<Spawned, ClientError> {
    let program = newest_daemon_program(daemon_program, channel);
    if program != daemon_program {
        tracing::info!(
            program = %program.display(),
            "starting the daemon of the newest build installed for the channel"
        );
    }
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
        program,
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
    use console_platform::builds;

    use super::*;
    use crate::fake::{options, unique_channel};

    /// Client.md "Hand-over": a client of an older build starts the newest build of its channel,
    /// ordered by (installed, name), never a build of another channel or one without a daemon.
    #[test]
    fn the_newest_build_of_the_channel_is_started() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("builds");
        let source = temp.path().join("source");
        std::fs::write(&source, b"program").unwrap();
        let exe = format!("{DAEMON_PROGRAM_NAME}{}", std::env::consts::EXE_SUFFIX);
        let daemon = [(source.clone(), PathBuf::from(&exe))];
        let channel = Channel::new("t-newest".to_owned()).unwrap();
        let other = Channel::new("t-other".to_owned()).unwrap();
        let old = builds::install(&root, "a-old", &channel, 1, &daemon).unwrap();
        let new = builds::install(&root, "b-new", &channel, 2, &daemon).unwrap();
        let foreign = builds::install(&root, "c-foreign", &other, 9, &daemon).unwrap();
        let host_only = [(source, PathBuf::from("console-host"))];
        builds::install(&root, "d-no-daemon", &channel, 9, &host_only).unwrap();
        let program = |build: &builds::Build| build.dir().join(&exe);

        assert_eq!(newest_daemon_program(&program(&old), &channel), program(&new));
        assert_eq!(newest_daemon_program(&program(&new), &channel), program(&new));
        // Installed in the same second: the name decides.
        let same = builds::install(&root, "b-newer", &channel, 2, &daemon).unwrap();
        assert_eq!(newest_daemon_program(&program(&old), &channel), program(&same));
        // A build of another channel asked for this one: this channel's newest.
        assert_eq!(newest_daemon_program(&program(&foreign), &channel), program(&same));
        assert_eq!(newest_daemon_program(&program(&old), &other), program(&foreign));
        // No build of the channel there, or no build directory: the program itself.
        let third = Channel::new("t-third".to_owned()).unwrap();
        assert_eq!(newest_daemon_program(&program(&old), &third), program(&old));
        let loose = temp.path().join(&exe);
        assert_eq!(newest_daemon_program(&loose, &channel), loose);
    }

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
