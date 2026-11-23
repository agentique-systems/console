//! Client errors (spec §7.3 "Errors", §7.5).

use std::time::Duration;

use console_platform::dirs::DirsError;
use console_platform::ipc::IpcError;
use console_platform::spawn::SpawnError;
use console_protocol::Channel;
use console_protocol::client::Reply;
use console_protocol::common::handshake::HandshakeError;
use console_protocol::common::{ConvertError, DaemonVersions, ErrorCode, ErrorReason, RemoteError};

/// Why a client operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ClientError {
    /// No daemon serves the channel, and starting one was not allowed
    /// ([`Autostart::Never`](crate::Autostart::Never)).
    #[error("no daemon is running on this channel")]
    NotRunning,
    /// The daemon did not become reachable, or did not complete the handshake, within
    /// [`ClientOptions::connect_timeout`](crate::ClientOptions::connect_timeout).
    #[error("the daemon was not reachable within {0:?}")]
    ConnectTimeout(Duration),
    /// The directories for the daemon's log could not be resolved or created.
    #[error("cannot prepare the daemon's directories: {0}")]
    Dirs(#[from] DirsError),
    /// The daemon could not be started.
    #[error("cannot start the daemon: {0}")]
    Spawn(#[from] SpawnError),
    /// The handshake failed on this side: the daemon acknowledged a version that was not
    /// offered, or sent a malformed acknowledgement.
    #[error("handshake failed: {0}")]
    Handshake(#[from] HandshakeError),
    /// The process that answered serves another channel than the one that was asked for.
    #[error("connected to a daemon for channel {actual} instead of {expected}")]
    WrongChannel {
        /// The channel in [`ClientOptions`](crate::ClientOptions).
        expected: Channel,
        /// The channel in the daemon's acknowledgement.
        actual: Channel,
    },
    /// The daemon answered the request with a typed error (spec §7.3). During the handshake
    /// this is how an incompatible protocol version is reported (`INCOMPATIBLE_VERSION`).
    #[error("the daemon refused the request: {0}")]
    Remote(#[from] RemoteError),
    /// The connection ended before the answer arrived, or had ended already. Whether a
    /// request that was sent was carried out is not known (spec §7.5); a mutating request is
    /// repeated with its [`Operation`](crate::Operation).
    #[error("the connection to the daemon is closed")]
    Disconnected,
    /// No answer arrived within the request timeout. The connection stays open; an answer
    /// that arrives later is dropped.
    #[error("no answer from the daemon within {0:?}")]
    Timeout(Duration),
    /// The daemon answered with a reply of another kind than the request asks for.
    #[error("the daemon sent an unexpected reply; expected {expected:?}")]
    UnexpectedReply {
        /// The reply kind the request asks for.
        expected: Reply,
    },
    /// The daemon's reply does not decode into the domain's types, or breaks their rules (spec
    /// §12.2 "IPC: typed validation of every message").
    #[error("the daemon's reply is malformed: {0}")]
    Malformed(ConvertError),
    /// The endpoint or the framing failed.
    #[error(transparent)]
    Ipc(#[from] IpcError),
    /// An [`Operation`](crate::Operation) was created longer ago than the daemon remembers
    /// operation IDs (spec §7.5: 5 minutes). Repeating it could carry it out a second time, so
    /// nothing was sent.
    #[error("the operation is {age:?} old; the daemon remembers operations for 5 minutes")]
    OperationExpired {
        /// How old the operation is.
        age: Duration,
    },
    /// An [`Operation`](crate::Operation) was sent to another daemon process before (another
    /// daemon instance ID, spec §7.2). That process may have carried it out, and this one
    /// cannot know; nothing was sent.
    #[error("the operation was sent to another daemon process; its outcome there is unknown")]
    AnotherDaemon,
}

impl ClientError {
    /// What the daemon speaks, when this is its refusal of the handshake for want of a common
    /// protocol major (spec §6.8 "Version skew"). With it a caller can say which side is older:
    /// compare the majors in `supported` with `console_protocol::client::CLIENT_SUPPORTED`.
    #[must_use]
    pub fn daemon_versions(&self) -> Option<&DaemonVersions> {
        match self {
            ClientError::Remote(remote) if remote.code == ErrorCode::IncompatibleVersion => {
                remote.daemon.as_deref()
            }
            _ => None,
        }
    }

    /// The error code, when the daemon answered with a typed error.
    #[must_use]
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            ClientError::Remote(remote) => Some(remote.code),
            _ => None,
        }
    }

    /// The reason the daemon gave with a typed error, if any (client protocol 2.3).
    #[must_use]
    pub fn reason(&self) -> Option<ErrorReason> {
        match self {
            ClientError::Remote(remote) => remote.reason,
            _ => None,
        }
    }
}
