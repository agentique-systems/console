//! The seam between the connection worker and the IPC client (spec §6.5, §7.1).
//!
//! The worker in [`super::worker`] only knows these traits. In the application they are
//! implemented over `console-client` ([`super::ClientConnector`]); in headless tests a scripted
//! fake plays the daemon, so reconnecting, resuming, backing off, typing and resizing are tested
//! without a daemon, a pipe or a window.
//!
//! # Two halves
//!
//! A connection is handed over as [`Connected`]: a **request half** ([`Link`], every method
//! `&self`) and an **event half** ([`LinkEvents`]). The worker waits for the next event and, at
//! the same time, for the next command of a view, a session that is being created, and a
//! resize that is under way; it makes requests while events are still arriving.
//!
//! * Requests that wait for an answer return a future. The client library is blocking; its
//!   implementation runs each such call on a helper thread and completes the future from there.
//!   So nothing here can block the thread that polls the worker, and dropping the worker cancels
//!   whatever it waits for.
//! * Requests of the ordered stream and input return when the request has been handed to the
//!   transport. Their answers arrive as events, in the order of the wire (`console-client`,
//!   "The ordering rule").
//!
//! There is deliberately no request here that stops the daemon, destroys a resource, or ends a
//! session: the GUI owns none of them (spec §4.5, §6.1).

use std::future::Future;
use std::pin::Pin;

use console_client::{InputReply, NewSession, OperationId, SessionInfo, StreamItem};
use console_domain::{DocumentId, LaunchSpec, ResourceId};
use console_render::document::Request;

use super::toy::{ToyEvent, ToyState};

/// A boxed future, as an object-safe trait method returns it.
pub type LinkFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Makes connections to the daemon (spec §6.5 "Handshake", §6.7 "Start and discovery").
///
/// The worker owns one connector for as long as its window exists and asks it for a new
/// connection whenever the previous one has ended.
pub trait Connector: Send + 'static {
    /// Connects to the daemon and completes the handshake, starting the daemon first if this
    /// connector is allowed to. Dropping the future abandons the attempt.
    ///
    /// The ordered stream of the connection is open when this returns (`console-client`: open
    /// the stream before subscribing to anything).
    fn connect(&mut self) -> LinkFuture<'_, Result<Connected, ConnectError>>;

    /// The program a new terminal session of this window starts: the user's default profile's
    /// shell, with an absolute path (spec §4.1, §10.5). `None`: the window starts no session
    /// and follows only the toy resource.
    fn shell(&self) -> Option<LaunchSpec> {
        None
    }
}

/// One connection to the daemon after the handshake, in its two halves (spec §6.5).
///
/// Dropping both closes the connection. That ends nothing in the daemon: its sessions and
/// resources outlive every client (spec §4.5 invariant).
pub struct Connected {
    /// Requests; callable while events are being received.
    pub link: Box<dyn Link>,
    /// Events, in the order the daemon sent them.
    pub events: Box<dyn LinkEvents>,
}

/// The request half of a connection (spec §6.3, §6.5). Every method takes `&self`.
pub trait Link: Send + Sync {
    /// The daemon at the other end, as it described itself in the handshake.
    fn daemon(&self) -> DaemonIdentity;

    /// Every toy resource the daemon has, each with its current value and sequence number.
    fn toy_list(&self) -> LinkFuture<'_, Result<Vec<ToyState>, LinkError>>;

    /// Creates a toy counter that ticks every `tick_interval_ms` milliseconds (0: only on
    /// request). It belongs to the daemon and outlives this connection.
    fn toy_create(&self, tick_interval_ms: u32) -> LinkFuture<'_, Result<ResourceId, LinkError>>;

    /// Subscribes this connection to `resource`, resuming after `last_seq` (0: from the
    /// start). The answer is [`ToyEvent::Replay`] or [`ToyEvent::Snapshot`]; the events after
    /// its `resume_seq` then arrive through [`LinkEvents::next_event`], in order, the first of
    /// them after this answer.
    fn toy_subscribe(
        &self,
        resource: ResourceId,
        last_seq: u64,
    ) -> LinkFuture<'_, Result<ToyEvent, LinkError>>;

    /// Starts a terminal session (spec §6.2, §6.6). `key` makes the request idempotent: the
    /// same key after a lost connection repeats the request and starts no second shell. The
    /// session belongs to the daemon and outlives this connection (spec §4.5).
    fn session_create(
        &self,
        key: OperationId,
        request: NewSession,
    ) -> LinkFuture<'static, Result<SessionInfo, LinkError>>;

    /// Asks for a PTY size (spec §6.3). Not part of the stream; not replayed by the daemon.
    fn session_resize(
        &self,
        session: ResourceId,
        cols: u16,
        rows: u16,
    ) -> LinkFuture<'static, Result<(), LinkError>>;

    /// Subscribes this connection to the session events of all sessions. The answer is
    /// [`StreamItem::Sessions`] on the event half; [`StreamItem::Session`] items follow.
    fn session_subscribe(&self) -> Result<(), LinkError>;

    /// A request of a document model (spec §6.5): subscribe, move the window, fetch rows. Its
    /// answer arrives on the event half, in its place among the deltas.
    fn document(&self, request: &Request) -> Result<(), LinkError>;

    /// Ends this connection's subscription to a document; nothing else (spec §4.5).
    fn document_unsubscribe(&self, document: DocumentId) -> Result<(), LinkError>;

    /// Sends input bytes without waiting (spec §6.3). The answer arrives as
    /// [`LinkEvent::Input`] with the same key.
    ///
    /// # Errors
    ///
    /// [`LinkError::Backlog`] when the connection takes no more input until replies have been
    /// taken; nothing was sent. Anything else: the connection is of no further use.
    fn send_input(
        &self,
        key: OperationId,
        session: ResourceId,
        bytes: &[u8],
    ) -> Result<(), LinkError>;
}

/// The event half of a connection.
pub trait LinkEvents: Send {
    /// The next event of this connection. Waits, without polling, until there is one. After
    /// [`LinkEvent::Closed`] the connection is of no further use.
    ///
    /// Dropping the future loses no event: the next call returns it.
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
    /// The 16 random bytes the daemon process chose when it started; `None` for a daemon that
    /// does not say. Another value than on the previous connection is another daemon process:
    /// every session id and idempotency key held is void (spec §6.2).
    pub instance: Option<[u8; 16]>,
}

/// What a [`LinkEvents`] delivers.
#[derive(Debug, Clone, PartialEq)]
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
    /// One item of the connection's ordered stream: session events, deltas, and the answers
    /// to stream requests, in the order of their frames on the wire.
    Stream(StreamItem),
    /// The daemon's answer to one input.
    Input(InputReply),
    /// The connection ended, or one of its streams can no longer be continued without a gap
    /// (a receiver fell too far behind). The text says why.
    Closed(String),
}

/// Why [`Connector::connect`] produced no connection.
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
    /// The daemon refused the request with a typed error; the connection is fine. Repeating
    /// the same request would get the same answer.
    #[error("the daemon refused the request: {0}")]
    Refused(String),
    /// [`Link::send_input`]: as many inputs as may be are waiting for their replies. Nothing
    /// was sent; send again once a reply has arrived.
    #[error("too many inputs are waiting for the daemon's answer")]
    Backlog,
    /// The request failed for another reason; the connection may be gone.
    #[error("{0}")]
    Failed(String),
}
