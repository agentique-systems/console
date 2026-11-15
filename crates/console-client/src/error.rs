//! Client errors (spec §6.5 "Errors").

use std::time::Duration;

use console_platform::dirs::DirsError;
use console_platform::ipc::IpcError;
use console_platform::spawn::SpawnError;
use console_protocol::error::DaemonVersions;
use console_protocol::{Channel, ConvertError, HandshakeError, RemoteError, pb};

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
    /// The request cannot be put on the wire, for example a launch spec with a path that is
    /// not UTF-8. Nothing was sent.
    #[error("the request cannot be sent: {0}")]
    InvalidArgument(#[from] ConvertError),
    /// The daemon's reply holds a longer list than the client takes
    /// ([`MAX_SESSIONS`](crate::MAX_SESSIONS)). The reply was dropped.
    #[error("the daemon's reply to {request} lists more than {limit} entries")]
    OversizedReply {
        /// The request that was sent.
        request: &'static str,
        /// The most entries the client takes.
        limit: usize,
    },
    /// [`Client::send_input`](crate::Client::send_input): as many inputs as may be are
    /// outstanding (sent, and their reply not yet taken from
    /// [`InputReplies`](crate::InputReplies)). Nothing was sent; the caller keeps the input.
    #[error("{limit} inputs are waiting for their replies to be taken")]
    InputBacklog {
        /// [`MAX_OUTSTANDING_INPUTS`](crate::MAX_OUTSTANDING_INPUTS).
        limit: usize,
    },
    /// [`StreamRequests`](crate::StreamRequests): as many requests as may be are unanswered.
    /// Nothing was sent.
    #[error("{limit} requests of the ordered stream are unanswered")]
    TooManyRequests {
        /// [`MAX_STREAM_REQUESTS`](crate::MAX_STREAM_REQUESTS).
        limit: usize,
    },
    /// [`StreamRequests`](crate::StreamRequests): the ordered stream these requests belong to
    /// has ended (its consumer fell behind, a new stream was opened, or its receiving half
    /// was dropped). Nothing was sent; open a new stream.
    #[error("the ordered stream of these requests has ended")]
    StreamClosed,
}

impl ClientError {
    /// What the daemon speaks, when this is its refusal of the handshake for want of a common
    /// protocol major and the daemon said so in fields (contract C-1.5; a daemon older than
    /// that says it in the message only, and this is `None`).
    ///
    /// With it a caller can say which side is older without reading the message (spec §6.7
    /// "Version skew"): compare the majors in `supported` with
    /// `console_protocol::version::CLIENT_SUPPORTED`.
    #[must_use]
    pub fn daemon_versions(&self) -> Option<&DaemonVersions> {
        match self {
            ClientError::Remote(remote) if remote.code == pb::ErrorCode::IncompatibleVersion => {
                remote.daemon.as_deref()
            }
            _ => None,
        }
    }
}
