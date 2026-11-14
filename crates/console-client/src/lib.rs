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

mod client;
mod error;
mod options;
mod start;

pub use client::{Client, ClientEvent, DaemonInfo, DisconnectReason, EVENT_QUEUE_CAPACITY};
pub use console_platform::spawn::{SpawnMethod, Spawned};
pub use error::ClientError;
pub use options::{Autostart, ClientOptions, default_daemon_program};
pub use start::{DAEMON_PROGRAM_NAME, DAEMON_STDIO_LOG};
