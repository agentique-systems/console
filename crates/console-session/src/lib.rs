//! The session engine and the daemon's side of the host protocol (spec §6.3, §14.1
//! `console-session`).
//!
//! Each kernel session runs in a session host process (`apps/console-host`) that owns its
//! pseudoterminal, its containment, and one emulator instance (spec §5.1, §6.3, D-04). This
//! crate holds what that process does that is not I/O, plus what the daemon needs to talk to
//! it:
//!
//! * [`engine`] — the [`Engine`]: pseudoterminal bytes in order through the emulator into
//!   reliable, sequenced output lines held until acknowledged within the 8 MB budget, live
//!   screens only while watched, input events into bytes, resize, interrupt, terminate, kill,
//!   and the host half of host protocol 1.0 (handshake, `status`, reliability, credit). Sans
//!   I/O: the driver feeds it and carries out its [`Action`]s.
//! * [`convert`] — the emulator's lines and screens in the domain's types.
//! * [`input`] — committed text and pastes into bytes (the key encoder joins in M1).
//! * [`registry`] — how a restarted daemon finds its hosts: endpoint names and registration
//!   files.
//! * [`daemon`] — the daemon half of host protocol 1.0, sans I/O ([`Link`]).
//! * [`connection`] — the daemon's connection to a host over the local endpoint, and the
//!   detached start of a host.
//! * [`frame`] — frames with their wire lengths, for credit.
//!
//! The emulator library is chosen by `console-terminal`'s features (spec §5.7); the engine is
//! generic over [`console_terminal::VtScreen`].
//!
//! [`registry`], [`daemon`], [`connection`], and [`frame`] depend only on `console-domain`,
//! `console-protocol`, and `console-platform`: they are the part the daemon uses, and they do
//! not reach the emulator or the pseudoterminal (spec §14.2).

pub mod connection;
pub mod convert;
pub mod daemon;
pub mod engine;
pub mod frame;
pub mod input;
pub mod registry;

pub use connection::{
    ConnectionError, HostCommandLine, HostConnection, connect, connect_when_listening, spawn_host,
};
pub use daemon::{DaemonIdentity, FromHost, Link, LinkError};
pub use engine::{Action, Engine, KernelPhase, ProtocolError, WriteCredit};
pub use registry::{Registration, RegistryError, host_endpoint};
