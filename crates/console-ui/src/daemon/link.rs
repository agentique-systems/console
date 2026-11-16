//! The seam between the connection worker and the IPC client (spec §7.1, §7.2).
//!
//! The worker in [`super::worker`] only knows these traits. In the application they are
//! implemented over `console-client` ([`super::ClientConnector`]); in headless tests a scripted
//! fake plays the daemon, so connecting, reconnecting, and backing off are tested without a
//! daemon, a pipe or a window.
//!
//! A connection is handed over as [`Connected`]: who the daemon is, and the [`Link`] that
//! tells when the connection has ended. Requests and stream messages join the link when a view
//! needs them.
//!
//! There is deliberately no request here that stops the daemon or ends anything in it: the GUI
//! owns nothing (spec §2.2 "Clients own no state that matters", §3.10).

use std::future::Future;
use std::pin::Pin;

/// A boxed future, as an object-safe trait method returns it.
pub type LinkFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Makes connections to the daemon (spec §6.8 "Start and discovery", §7.2).
///
/// The worker owns one connector for as long as its window exists and asks it for a new
/// connection whenever the previous one has ended.
pub trait Connector: Send + 'static {
    /// Connects to the daemon and completes the handshake, starting the daemon first if this
    /// connector is allowed to. Dropping the future abandons the attempt.
    fn connect(&mut self) -> LinkFuture<'_, Result<Connected, ConnectError>>;
}

/// One connection to the daemon after the handshake (spec §7.2).
///
/// Dropping it closes the connection. That ends nothing in the daemon (spec §3.10 invariant,
/// §7.5).
pub struct Connected {
    /// The daemon at the other end, as it described itself in the handshake.
    pub daemon: DaemonIdentity,
    /// The connection.
    pub link: Box<dyn Link>,
}

/// An open connection.
pub trait Link: Send {
    /// Completes when the connection has ended, with the reason as text. Waits without
    /// polling.
    fn closed(&mut self) -> LinkFuture<'_, String>;
}

/// The daemon a [`Link`] is connected to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonIdentity {
    /// The daemon's version string. Untrusted text: shown only through
    /// [`display_line`](super::display_line).
    pub version: String,
    /// The value the daemon process chose when it started (spec §7.2). Another value than on
    /// the previous connection is another daemon process.
    pub instance: [u8; 16],
}

/// Why [`Connector::connect`] produced no connection.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConnectError {
    /// A daemon answered, but the two sides share no protocol version (spec §6.8 "Version
    /// skew", §7.2). Trying again soon cannot help.
    #[error("{detail}")]
    Incompatible {
        /// Which side is older, as far as that is known, and the versions involved.
        detail: String,
    },
    /// Anything else: no daemon, the daemon could not be started, the handshake failed. Worth
    /// another attempt.
    #[error("{0}")]
    Failed(String),
}
