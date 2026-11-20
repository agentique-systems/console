//! The daemon's side of its session hosts (spec §6.3, §6.4 "Kernel manager: starts,
//! supervises, reconnects to, and ends session hosts", §6.8, §10.4).
//!
//! Each kernel session runs in a session host process (`apps/console-host`) that owns its
//! pseudoterminal, containment, and emulator; the daemon never does (spec §14.2). What the daemon
//! needs to work with hosts lives here:
//!
//! * [`link`] — the daemon half of host protocol 1.0, sans I/O ([`Link`]): the handshake,
//!   `status`, reliable delivery with acknowledgements after flush, both credit windows, and
//!   input sequence numbers.
//! * [`connection`] — the same over a host's private endpoint ([`HostConnection`]), the detached
//!   start of a host ([`spawn_host`]), and the registry reader ([`discover`]) with which a
//!   restarted daemon finds its hosts.
//! * [`logs`] — the bounds of the hosts' logs.
//! * [`supervisor`] — the task that serves one kernel session's host for the kernel manager
//!   (`crate::notebook::kernels`): start, connect, resume, relay, reconnect.
//! * [`release`] — letting the host of a session the store records as ended exit (a daemon
//!   that died between storing the end and acknowledging it), never by ending a kernel.
//!
//! The session host's own tests use [`link`] and [`connection`] as their test daemon.

pub mod connection;
pub mod link;
pub mod logs;
pub mod release;
pub mod supervisor;

pub use connection::{
    ConnectionError, Discovered, HostCommandLine, HostConnection, connect, connect_when_listening,
    discover, spawn_host,
};
pub use link::{DaemonIdentity, FromHost, Link, LinkError};
pub use supervisor::{HostContext, Start};
