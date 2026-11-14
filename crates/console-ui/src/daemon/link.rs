//! The seam between the connection worker and the IPC client (spec §6.5, §7.1).
//!
//! The worker in [`super::worker`] only knows these two traits. In the application they are
//! implemented over `console-client` ([`super::ClientConnector`]); in headless tests a scripted
//! fake plays the daemon, so reconnecting, resuming and backing off are tested without a
//! daemon, a pipe or a window.
//!
//! Every operation is a future. The client library is blocking; its implementation runs each
//! call on a helper thread and completes the future from there. So nothing here can block the
//! thread that polls the worker, and dropping the worker cancels whatever it waits for.
//!
//! There is deliberately no request here that stops the daemon or destroys a resource: the
//! GUI owns neither (spec §4.5, §6.1).

use std::future::Future;
use std::pin::Pin;

use console_domain::ResourceId;

use super::toy::{ToyEvent, ToyState};

/// A boxed future, as an object-safe trait method returns it.
pub type LinkFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Makes connections to the daemon (spec §6.5 "Handshake", §6.7 "Start and discovery").
///
/// The worker owns one connector for as long as its window exists and asks it for a new
/// [`Link`] whenever the previous one has ended.
pub trait Connector: Send + 'static {
    /// Connects to the daemon and completes the handshake, starting the daemon first if this
    /// connector is allowed to. Dropping the future abandons the attempt.
    fn connect(&mut self) -> LinkFuture<'_, Result<Box<dyn Link>, ConnectError>>;
}

/// One connection to the daemon after the handshake (spec §6.5).
///
/// Dropping a link closes the connection. That ends nothing in the daemon: its resources
/// outlive every client (spec §4.5 invariant).
pub trait Link: Send {
    /// The daemon at the other end, as it described itself in the handshake.
    fn daemon(&self) -> DaemonIdentity;

    /// Every toy resource the daemon has, each with its current value and sequence number.
    fn toy_list(&mut self) -> LinkFuture<'_, Result<Vec<ToyState>, LinkError>>;

    /// Creates a toy counter that ticks every `tick_interval_ms` milliseconds (0: only on
    /// request). It belongs to the daemon and outlives this connection.
    fn toy_create(
        &mut self,
        tick_interval_ms: u32,
    ) -> LinkFuture<'_, Result<ResourceId, LinkError>>;

    /// Subscribes this connection to `resource`, resuming after `last_seq` (0: from the
    /// start). The answer is [`ToyEvent::Replay`] or [`ToyEvent::Snapshot`]; the events after
    /// its `resume_seq` then arrive through [`Link::next_event`], in order, the first of them
    /// after this answer.
    fn toy_subscribe(
        &mut self,
        resource: ResourceId,
        last_seq: u64,
    ) -> LinkFuture<'_, Result<ToyEvent, LinkError>>;

    /// The next event of this connection. Waits, without polling, until there is one. After
    /// [`LinkEvent::Closed`] the link is of no further use.
    fn next_event(&mut self) -> LinkFuture<'_, LinkEvent>;
}

/// The daemon a [`Link`] is connected to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonIdentity {
    /// The daemon's version string. Untrusted text: shown only through
    /// [`display_line`](super::display_line).
    pub version: String,
    /// The daemon's process ID.
    pub pid: u32,
    /// True when this connection started the daemon and could not detach it from the job of
    /// the program that started the GUI: the daemon dies with that job (spec §6.7). The window
    /// warns the user.
    pub dies_with_launcher: bool,
}

/// What a [`Link`] delivers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkEvent {
    /// A toy counter changed.
    Toy {
        /// The resource that changed.
        resource: ResourceId,
        /// The sequence number of the change.
        seq: u64,
        /// The counter's value after it.
        value: u64,
    },
    /// The connection ended, or its event stream can no longer be continued without a gap
    /// (the receiver fell too far behind). The text says why.
    Closed(String),
}

/// Why [`Connector::connect`] produced no link.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConnectError {
    /// A daemon answered, but the two sides share no protocol version (spec §6.5, §6.7).
    /// Trying again soon cannot help.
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

/// Why a request on a [`Link`] failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LinkError {
    /// The daemon has no such resource (any more).
    #[error("the daemon has no such resource")]
    NotFound,
    /// The request failed for another reason; the connection may be gone.
    #[error("{0}")]
    Failed(String),
}
