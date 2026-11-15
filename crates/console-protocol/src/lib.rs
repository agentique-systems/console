//! Console wire protocols (spec §6.3, §7). No I/O, no GPUI.
//!
//! * [`client`] — the client ↔ daemon protocol (spec §7): `proto/console/client/v1`.
//! * [`host`] — the daemon ↔ session host protocol (spec §6.3): `proto/console/host/v1`.
//! * [`common`] — what both share (`proto/console/common/v1`): the handshake, typed errors,
//!   frame limits, and the wire forms of the domain types of spec §2, with conversions.
//! * [`frame`] — length-prefixed framing over any ordered byte stream (spec §7.2).
//! * [`version`] — protocol `major.minor` and negotiation (spec §7.2).
//! * [`endpoint`] — release channels; the native transports live in `console-platform`.
//!
//! The crate is runtime-agnostic: the daemon, the session hosts, the GUI, and the CLI drive the
//! same sans-I/O codec and handshake functions (spec §14.3).
//!
//! The modules [`pb`], [`convert`], [`error`], and [`handshake`] and the [`capability`]
//! constants carry the `console.v1` protocol, which is not part of the spec §6.3 and §7
//! protocols; new code does not use them.

pub mod client;
pub mod common;
pub mod convert;
pub mod endpoint;
pub mod error;
pub mod frame;
pub mod handshake;
pub mod host;
pub mod version;

/// Generated protobuf types for package `console.v1`.
#[allow(missing_docs, clippy::doc_markdown)]
pub mod pb {
    include!(concat!(env!("OUT_DIR"), "/console.v1.rs"));
}

/// Generated code of the `console.common.v1`, `console.client.v1`, and `console.host.v1`
/// packages, nested the way prost refers across packages; re-exported as `common::pb`,
/// `client::pb`, and `host::pb`.
#[allow(missing_docs, clippy::doc_markdown, clippy::large_enum_variant, clippy::enum_variant_names)]
mod wire {
    pub mod console {
        pub mod common {
            pub mod v1 {
                include!(concat!(env!("OUT_DIR"), "/console.common.v1.rs"));
            }
        }
        pub mod client {
            pub mod v1 {
                include!(concat!(env!("OUT_DIR"), "/console.client.v1.rs"));
            }
        }
        pub mod host {
            pub mod v1 {
                include!(concat!(env!("OUT_DIR"), "/console.host.v1.rs"));
            }
        }
    }
}

/// Capability strings exchanged in the `console.v1` handshake. Capabilities are additive
/// feature flags inside one protocol major; unknown capabilities are ignored.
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
