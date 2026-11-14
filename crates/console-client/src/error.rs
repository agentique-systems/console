//! Client errors (spec §6.5 "Errors").

use std::time::Duration;

use console_platform::dirs::DirsError;
use console_platform::ipc::IpcError;
use console_platform::spawn::SpawnError;
use console_protocol::{Channel, HandshakeError, RemoteError};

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
    #[error("connected to a daemon for channel {actual:?} instead of {expected}")]
    WrongChannel {
        /// The channel in [`ClientOptions`](crate::ClientOptions).
        expected: Channel,
        /// The channel name in the daemon's acknowledgement.
        actual: String,
    },
    /// The daemon answered the request with a typed error. During the handshake this is how
    /// an incompatible protocol version is reported (`INCOMPATIBLE_VERSION`).
    #[error("the daemon refused the request: {0}")]
    Remote(#[from] RemoteError),
    /// The connection ended before the reply arrived, or had ended already.
    #[error("the connection to the daemon is closed")]
    Disconnected,
    /// No reply arrived within the request timeout. The connection stays open; a reply that
    /// arrives later is dropped.
    #[error("no reply from the daemon within {0:?}")]
    Timeout(Duration),
    /// The daemon answered with a reply of another kind than the request asks for.
    #[error("the daemon sent an unexpected reply to {request}")]
    UnexpectedReply {
        /// The request that was sent.
        request: &'static str,
    },
    /// The endpoint or the framing failed.
    #[error(transparent)]
    Ipc(#[from] IpcError),
}
