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
//! * Session events, document deltas, and the replies a document model needs travel on the
//!   connection's ordered stream ([`Client::open_stream`]), never on [`Client::events`]; see
//!   the next sections for its ordering rule, its bounds, and what the GUI's connection
//!   worker must do.
//!
//! # Sessions and documents (contract C-1.5)
//!
//! * Blocking, typed: [`Client::session_create`]`(key, &NewSession) -> SessionInfo`,
//!   [`Client::session_list`]`() -> Vec<SessionInfo>`,
//!   [`Client::session_input`]`(key, session, &[u8]) -> u64`,
//!   [`Client::session_resize`]`(session, cols, rows) -> SessionSize`,
//!   [`Client::session_terminate`]`(key, session, force)`; each `Result<_, ClientError>`.
//!   `key` is an [`OperationId`] ([`OperationId::fresh`], [`OperationId::from_bytes`]): the
//!   same key repeats the same request after a reconnect.
//! * Input that does not wait: [`Client::send_input`]`(key, session, &[u8]) -> Result<()>`;
//!   its answers on [`Client::input_replies`]`() -> InputReplies` (`recv`, `recv_timeout`,
//!   `try_recv` give an [`InputReply`] `{ key, session, result: Result<u64, Failure> }`;
//!   `outstanding()`).
//! * The ordered stream: [`Client::open_stream`]`() -> (StreamRequests, OrderedStream)`.
//!   [`StreamRequests`] sends `session_subscribe()`, `document_subscribe(request)`,
//!   `block_rows(request)`, `document_set_window(request)`, `document_unsubscribe(document)`,
//!   each `Result<(), ClientError>`; [`OrderedStream`] yields [`StreamItem`]s (`recv`,
//!   `recv_timeout`, `try_recv`) until a [`StreamEnd`].
//! * Facts: [`DaemonInfo::instance_id`], [`ClientError::daemon_versions`],
//!   [`Client::stats`]`() -> ClientStats`.
//!
//! **The ordering rule.** Every item of the ordered stream is queued by the one thread that
//! reads the connection, at the moment its frame is read, so items are in the order of their
//! frames on the wire. Nothing is held back or reordered: a delta that follows a page, a row
//! answer, or a window answer on the wire is never delivered before it.
//!
//! # Bounds
//!
//! | What | Bound | At the bound |
//! |---|---|---|
//! | Items in the ordered stream | [`STREAM_QUEUE_ITEMS`]: 4,096 | the stream ends, `Lagged` |
//! | Decoded memory in it (estimate) | [`STREAM_QUEUE_BYTES`]: 64 MiB | the stream ends, `Lagged` |
//! | One message, decoded | 64 MiB | dropped, counted; a reply fails |
//! | Unanswered stream requests ¹ | [`MAX_STREAM_REQUESTS`]: 1,024 | `TooManyRequests` |
//! | Outstanding inputs ² | [`MAX_OUTSTANDING_INPUTS`]: 1,024 | `InputBacklog` |
//! | Blocks in one page | [`MAX_PAGE_BLOCKS`]: 16,384 | the subscribe fails |
//! | Ops in one delta | [`MAX_DELTA_OPS`]: 16,384 | dropped, counted |
//! | Sessions in one list | [`MAX_SESSIONS`]: 4,096 | dropped, counted; the call fails |
//! | Waiting for an answer | 30 s | `Timeout`, in the answer's place |
//!
//! ¹ A subscribe request counts until its first snapshot is complete. ² Sent, and the reply
//! not yet taken. At a bound marked with an error, nothing is sent.
//!
//! The memory of an item is estimated as the size of its frame plus the arrays of every
//! repeated field at every depth (rows, style runs, blocks, ops, sessions), so a frame of
//! empty entries counts at what it decodes to. One frame can cost more while it is decoded,
//! before it is measured: at most `n * 353` bytes for a frame of `n` bytes, about 1.4 GiB
//! for a 4 MiB frame of empty session descriptions (the crate's `cost` module derives it).
//!
//! # What the GUI's connection worker must do
//!
//! * **Drain [`InputReplies`]** all the time. Typing stops with [`ClientError::InputBacklog`]
//!   once 1,024 replies are not taken.
//! * Keep each input's key and bytes until its reply has arrived; after a reconnect send the
//!   unanswered ones again, in order, with the same keys.
//! * Open the stream **before** subscribing, and hand every `Subscribed`, `Delta`, `Rows`,
//!   `RowsFailed`, `Window` and `SubscribeFailed` item to the document model it belongs to,
//!   in the order received. **Deltas are not filtered by document**: the consumer routes
//!   them by `document_id`.
//! * When the stream ends (`Lagged`, `Replaced`, `Disconnected`): call `connection_reset` on
//!   every document view, open a new stream (on a new connection after `Disconnected`), send
//!   [`StreamRequests::session_subscribe`] again, and subscribe every view again from its
//!   last applied sequence number (spec §6.5 "Reliability").
//! * After a reconnect, send each pane's size again ([`Client::session_resize`]): a resize
//!   is not part of the stream and is not replayed.
//! * Compare [`DaemonInfo::instance_id`](crate::DaemonInfo::instance_id) with the one of the
//!   previous connection. Another value is another daemon process: every session id,
//!   subscription, sequence number and idempotency key held is void.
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
mod cost;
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
