//! The client side of the client protocol (spec §7, contract C-2.3: client protocol 2.3, and
//! 2.0 to 2.2 with a daemon of an earlier minor), shared by the GUI, the CLI, and tests.
//!
//! Connect to the per-user daemon of a release channel, starting it on demand and detached
//! (spec §6.8); complete the handshake (spec §7.2); send requests, each of which gets exactly
//! one answer (spec §7.5); repeat mutating requests after a lost connection without carrying
//! them out twice ([`Operation`], spec §7.5); and receive stream messages ([`Client::events`]).
//! The API is blocking and runtime-agnostic, so the GUI can drive it from GPUI background tasks
//! without Tokio. No Tokio type appears in it.
//!
//! ```no_run
//! use console_client::{Autostart, Client, ClientOptions, default_daemon_program};
//! use console_protocol::Channel;
//! use console_protocol::common::handshake::ClientKind;
//!
//! let mut options = ClientOptions::new(Channel::dev(), ClientKind::Cli);
//! options.autostart = Autostart::if_absent(default_daemon_program()?);
//! let client = Client::connect(&options)?;
//! let status = client.daemon_status()?;
//! println!("daemon {} serves {} clients", status.daemon_version, status.clients);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Reconnecting
//!
//! A [`Client`] is one connection. When it ends, every clone fails with
//! [`ClientError::Disconnected`] and the event receivers get [`ClientEvent::Disconnected`]. The
//! caller connects again. Closing or losing a client never ends anything in the daemon (spec
//! §3.10 invariant, §7.5).
//!
//! * **A new daemon process** has another instance ID ([`DaemonInfo::instance`],
//!   [`Client::same_daemon`]): every sequence number the caller held is void (spec §7.2).
//! * **A mutating request that was not answered** may or may not have been carried out (spec
//!   §7.5). The caller performs the same [`Operation`] again on the new connection; the daemon
//!   answers with the first outcome instead of carrying it out twice. An operation older than
//!   5 minutes, or one first sent to another daemon process, is not sent again
//!   ([`ClientError::OperationExpired`], [`ClientError::AnotherDaemon`]). High-rate requests
//!   (keystrokes, resizes, pane state) that must survive a lost connection are numbered in an
//!   [`OperationStream`], which keeps the daemon's memory per stream, not per keystroke.
//!
//! # Ordering
//!
//! Answers and stream messages travel on one connection, and each receiver from
//! [`Client::events`] sees the stream messages in the order the daemon sent them. Requests of
//! one thread are on the wire in the order of its calls.
//!
//! # Blocking and backpressure
//!
//! Every call returns in bounded time: an answer that does not come is
//! [`ClientError::Timeout`], and a daemon that does not even take requests ends the connection
//! ([`ClientError::Disconnected`]). The daemon never disconnects a client for sending requests
//! quickly; it reads them only as fast as it can answer (spec §6.5). It does disconnect a
//! client that does not keep up with its stream messages, which this library prevents on the
//! transport level by always reading; a slow consumer shows up as a closed [`EventReceiver`]
//! instead.
//!
//! # A notebook
//!
//! Typed requests for what a notebook surface shows and sends ([`Client::subscribe_document`],
//! [`Client::fetch_output`], [`Client::subscribe_screen`], [`Client::input`],
//! [`Client::paste`], [`Client::resize`], [`Client::complete`], [`Client::query_history`],
//! [`Client::subscribe_kernel_sessions`], …) decode their replies into the domain's types, and
//! [`StreamMessage::decode`] does the same for what arrives on [`Client::events`] (spec §7.4).
//! With feature `fake`, `fake::NotebookDaemon` serves a notebook in the test process, and every
//! request of client protocol 2.3 with simple in-memory behaviour. [`find::Find`] keeps one find
//! in output (spec §3.8, F-019) over the pages of [`Client::search`]. Since 2.3: run marks and
//! batches ([`Client::set_run_marks`], [`Client::run_cells`]), typed output items and assets
//! ([`Client::fetch_item`], [`Client::fetch_asset`]), and paths and links
//! ([`Client::translate_path`], [`Client::resolve_link`]).
//!
//! # The workbench
//!
//! Typed requests for workspaces, views, layout transactions, surfaces, and the kernel
//! lifecycle ([`Client::list_workspaces`], [`Client::apply_layout`], [`Client::close_view`],
//! [`Client::create_surface`], [`Client::restart_kernel`], …; spec §3.9, §3.10). Lists are read
//! whole, at most [`MAX_PAGES`] pages each. Since 2.3: runbook import
//! ([`Client::import_runbook`]), workspace settings, the workbench stream
//! ([`Client::subscribe_workbench`]), profiles on demand ([`Client::detect_profiles`],
//! [`Client::set_default_profile`]), and the daemon's hand-over ([`Client::hand_over_daemon`]).
//!
//! # Runbooks
//!
//! [`runbook`] parses a runbook (a Markdown file, spec §3.7) into the cells of an import and
//! writes a notebook's cells back as one; the GUI and the CLI share it. [`window`] says whether a
//! window is open on a data directory, so that the CLI shows things in it or starts one.

mod client;
mod error;
#[cfg(any(test, feature = "fake"))]
pub mod fake;
#[cfg(test)]
mod features_tests;
pub mod find;
mod notebook;
#[cfg(test)]
mod notebook_tests;
mod operation;
mod options;
pub mod runbook;
mod start;
mod stream;
#[cfg(test)]
mod tests;
pub mod window;
mod workbench;

pub use client::{
    Answer, Client, ClientEvent, ClientStats, DaemonInfo, DisconnectReason, EVENT_QUEUE_CAPACITY,
    EventReceiver, Request,
};
pub use console_platform::spawn::{SpawnMethod, Spawned};
pub use error::ClientError;
pub use notebook::{HistoryPage, OutputLines, PASTE_PART_BYTES, PASTE_RETRY_PAUSES, paste_parts};
pub use operation::{Operation, OperationStream};
pub use options::{Autostart, ClientOptions, default_daemon_program};
pub use start::{DAEMON_PROGRAM_NAME, DAEMON_STDIO_LOG, newest_daemon_program};
pub use stream::{StreamMessage, Subscription, Unsubscribed, UnsubscribedReason};
pub use workbench::MAX_PAGES;
