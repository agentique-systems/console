//! Client side of the Console IPC (spec §6.5, §6.7; ADR-017).
//!
//! Shared by the GUI, the CLI, and tests: connect to the per-user daemon for a release
//! channel (starting it on demand), complete the handshake, send requests, and receive
//! stream events. The API is blocking and runtime-agnostic, so the GUI can drive it from
//! GPUI background tasks without Tokio. No Tokio type appears in it.
//!
//! ```no_run
//! use console_client::{Autostart, Client, ClientEvent, ClientOptions, default_daemon_program};
//! use console_protocol::{Channel, pb};
//!
//! // First thing in `main` of every program that may start the daemon (see `Autostart`).
//! if let Some(code) = console_platform::spawn::broker_helper_main() {
//!     std::process::exit(code);
//! }
//!
//! let mut options = ClientOptions::new(Channel::stable(), pb::ClientKind::Cli);
//! options.autostart = Autostart::if_absent(default_daemon_program()?);
//! let client = Client::connect(&options)?;
//!
//! // Ask for the event stream before subscribing, so no event can be missed.
//! let events = client.events();
//! let toy = client.toy_create(1000)?;
//! let subscription = client.toy_subscribe(toy, 0)?;
//! assert!(!subscription.snapshot);
//! if let Ok(ClientEvent::Stream(body)) = events.recv()
//!     && let pb::server_frame::Body::ToyEvent(event) = *body
//! {
//!     println!("counter is {} at seq {}", event.value, event.seq);
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Reconnecting
//!
//! A [`Client`] is one connection. When it ends, every clone fails with
//! [`ClientError::Disconnected`] and the event receivers get [`ClientEvent::Disconnected`].
//! The caller connects again and subscribes with the last sequence number it applied; the
//! daemon replays what was missed or answers with a snapshot (spec §6.5 "Reliability").
//! Closing or losing a client never ends a resource in the daemon (spec §4.5 invariant).
//!
//! # Ordering guarantees
//!
//! The daemon sends everything one request causes in the order it happened:
//!
//! * **An event caused by a request is sent to its sender before the reply.** If a
//!   connection is subscribed to a resource and changes it (`toy_bump`), the event for that
//!   change is in the connection's event receivers by the time the call returns, and so is
//!   every earlier event. A caller may therefore treat the sequence number in the reply as
//!   already applied.
//! * **The reply to a subscription is sent before the first event of that subscription**, and
//!   the replayed events before any later one, so the stream has neither a gap nor a
//!   duplicate.
//! * Replies and events travel on one connection, and each receiver from
//!   [`Client::events`] sees the events in the order the daemon sent them.
//!
//! # Blocking and backpressure
//!
//! Every call returns in bounded time: a reply that does not come is
//! [`ClientError::Timeout`], and a daemon that does not even take requests ends the connection
//! ([`ClientError::Disconnected`]). The daemon never disconnects a client for sending requests
//! quickly; it reads them only as fast as it can answer. It does disconnect a client that does
//! not keep up with its *event stream*, which this library prevents on the transport level by
//! always reading; a slow consumer shows up as a closed [`EventReceiver`] instead.

mod client;
mod error;
#[cfg(test)]
mod fake;
mod options;
mod queue;
mod route;
mod session;
mod start;
mod stream;
#[cfg(test)]
mod tests;

pub use client::{
    Client, ClientEvent, DaemonInfo, DisconnectReason, EVENT_QUEUE_CAPACITY, EventReceiver,
};
pub use console_platform::spawn::{SpawnMethod, Spawned};
pub use console_protocol::error::DaemonVersions;
pub use error::ClientError;
pub use options::{Autostart, ClientOptions, default_daemon_program};
pub use route::ClientStats;
pub use session::{MAX_SESSIONS, NewSession, OperationId, SessionInfo, SessionSize, Wire};
pub use start::{DAEMON_PROGRAM_NAME, DAEMON_STDIO_LOG};
pub use stream::{
    Failure, InputReplies, InputReply, MAX_DELTA_OPS, MAX_OUTSTANDING_INPUTS, MAX_PAGE_BLOCKS,
    MAX_STREAM_REQUESTS, OrderedStream, STREAM_QUEUE_BYTES, STREAM_QUEUE_ITEMS, StreamEnd,
    StreamItem, StreamRequests,
};
