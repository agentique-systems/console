//! Console client↔daemon IPC contract (spec §6.5, ADR-010).
//!
//! * [`pb`] — the protobuf schema (`proto/console/v1/ipc.proto`), compiled with `prost`.
//! * [`frame`] — length-prefixed framing over any ordered byte stream.
//! * [`version`] — protocol `major.minor` and negotiation (spec §6.7 "Version skew").
//! * [`handshake`] — building and validating `Hello` / `HelloAck`.
//! * [`endpoint`] — the abstract per-user local endpoint and release channels. The native
//!   transports (named pipes, Unix sockets) live in `console-platform`.
//! * [`error`] — typed wire errors.
//! * [`convert`] — domain types to and from their wire forms.
//!
//! This crate performs no I/O and is runtime-agnostic: the daemon (Tokio), the GUI (GPUI's
//! executor), and the CLI all drive the same sans-I/O codec and handshake functions.

pub mod convert;
pub mod endpoint;
pub mod error;
pub mod frame;
pub mod handshake;
pub mod version;

/// Generated protobuf types for package `console.v1`.
#[allow(missing_docs, clippy::doc_markdown)]
pub mod pb {
    include!(concat!(env!("OUT_DIR"), "/console.v1.rs"));
}

/// Capability strings exchanged in the handshake. Capabilities are additive feature flags
/// inside one protocol major; unknown capabilities are ignored.
pub mod capability {
    /// The M0 toy resource (removed once terminal sessions exist).
    pub const TOY: &str = "toy.v1";
    /// Terminal sessions and content documents (`session.proto`). Unstable until the
    /// Milestone 2 exit, hence `v0`.
    pub const SESSIONS: &str = "sessions.v0";
}

pub use convert::ConvertError;
pub use endpoint::{Channel, ChannelError};
pub use error::RemoteError;
pub use frame::{DEFAULT_MAX_FRAME_LEN, FrameCodec, FrameError, STREAM_FRAME_TARGET_LEN};
pub use handshake::{AcceptedHello, HandshakeError};
pub use version::{NegotiationError, ProtocolVersion};
