//! How to connect (spec §6.7 "Start and discovery").

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use console_protocol::{Channel, pb};

use crate::start::DAEMON_PROGRAM_NAME;

/// Whether [`Client::connect`](crate::Client::connect) may start the daemon (spec §6.7: "The
/// GUI or CLI starts it on demand when the socket is absent").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Autostart {
    /// Fail with [`ClientError::NotRunning`](crate::ClientError::NotRunning) when no daemon
    /// serves the channel.
    Never,
    /// Start the daemon, detached, when none serves the channel.
    ///
    /// **Every executable that connects with this variant must begin `main` with the broker
    /// hook**, because starting the daemon from inside a job object needs it on Windows:
    ///
    /// ```no_run
    /// if let Some(code) = console_platform::spawn::broker_helper_main() {
    ///     std::process::exit(code);
    /// }
    /// ```
    ///
    /// Without it the daemon may be started inside the launcher's job and die with it; see
    /// [`Client::spawned`](crate::Client::spawned).
    IfAbsent {
        /// The daemon executable, as an absolute path. See [`default_daemon_program`].
        daemon_program: PathBuf,
        /// Passed to the daemon as `--data-dir`: everything it stores goes under this root.
        /// `None` uses the per-user locations of the channel (spec §10.1). Tests always set it.
        data_dir: Option<PathBuf>,
        /// Further daemon arguments, appended after `--channel` and `--data-dir`; for example
        /// `--idle-exit-secs 5` in tests or `--log-level debug`.
        daemon_args: Vec<OsString>,
    },
}

impl Autostart {
    /// Start `daemon_program` when no daemon serves the channel, with the per-user
    /// directories and no further arguments.
    #[must_use]
    pub fn if_absent(daemon_program: PathBuf) -> Self {
        Self::IfAbsent { daemon_program, data_dir: None, daemon_args: Vec::new() }
    }
}

/// What [`Client::connect`](crate::Client::connect) needs to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientOptions {
    /// The release channel whose daemon to reach (spec §6.7).
    pub channel: Channel,
    /// What kind of client this is; sent in the handshake (spec §6.5).
    pub client_kind: pb::ClientKind,
    /// This client's version string; sent in the handshake for diagnostics.
    pub client_version: String,
    /// Whether the daemon may be started when it is absent.
    pub autostart: Autostart,
    /// Upper bound for connecting, starting the daemon if needed, and the handshake.
    pub connect_timeout: Duration,
}

impl ClientOptions {
    /// Options with this crate's version, no autostart, and a 10 s connect timeout.
    #[must_use]
    pub fn new(channel: Channel, client_kind: pb::ClientKind) -> Self {
        Self {
            channel,
            client_kind,
            client_version: env!("CARGO_PKG_VERSION").to_owned(),
            autostart: Autostart::Never,
            connect_timeout: Duration::from_secs(10),
        }
    }
}

/// Where the daemon binary of this install is expected: next to the current executable
/// (spec §6.7: binaries of one version are installed together at a versioned path).
pub fn default_daemon_program() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .ok_or_else(|| io::Error::other("the current executable has no parent directory"))?;
    Ok(dir.join(format!("{DAEMON_PROGRAM_NAME}{}", std::env::consts::EXE_SUFFIX)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_daemon_is_expected_next_to_the_current_executable() {
        let program = default_daemon_program().unwrap();
        assert!(program.is_absolute());
        assert_eq!(program.parent(), std::env::current_exe().unwrap().parent());
        assert_eq!(program.file_stem().unwrap(), "consoled");
        assert_eq!(
            program.extension().is_some(),
            !std::env::consts::EXE_SUFFIX.is_empty(),
            "the platform's executable suffix is used"
        );
    }

    #[test]
    fn default_options_never_start_a_daemon() {
        let options = ClientOptions::new(Channel::dev(), pb::ClientKind::Cli);
        assert_eq!(options.autostart, Autostart::Never);
        assert_eq!(options.connect_timeout, Duration::from_secs(10));
        assert!(!options.client_version.is_empty());
    }
}
