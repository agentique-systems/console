//! What the client protocol (spec §7) and the host protocol (spec §6.3) share: framing limits,
//! the handshake, typed errors, and the wire forms of the domain types of spec §2.
//!
//! * [`pb`] — generated types of `proto/console/common/v1/common.proto`.
//! * [`convert`] — domain types to and from their wire forms, with validation.
//! * [`handshake`] — `Hello` / `HelloAck` and version negotiation (spec §7.2).
//! * [`error`] — the typed errors of spec §7.3.

pub mod convert;
pub mod error;
pub mod handshake;

use crate::frame::FrameCodec;

/// Generated types of package `console.common.v1`.
pub use crate::wire::console::common::v1 as pb;
pub use convert::{ConvertError, WireId};
pub use error::{DaemonVersions, ErrorCode, ErrorReason, RemoteError};

/// Largest frame payload of the client and host protocols, in bytes: 1 MiB *(tunable)*
/// (spec §7.2).
pub const MAX_FRAME_LEN: usize = 1024 * 1024;

/// Target size of one stream message, in bytes: 64 KiB (spec §7.2). Producers split larger
/// content (snapshot pages, output batches, screen updates) into several messages; the codec
/// does not enforce it.
pub const STREAM_TARGET_LEN: usize = 64 * 1024;

/// Most bytes of completion items in one reply *(tunable)*: three quarters of a frame, which
/// leaves room for the rest of the reply (spec §7.2, §4.8). A reply is cut there, never split.
pub const COMPLETION_ITEMS_BUDGET: usize = MAX_FRAME_LEN / 4 * 3;

/// The frame codec of the client and host protocols, limited to [`MAX_FRAME_LEN`].
#[must_use]
pub const fn codec() -> FrameCodec {
    FrameCodec::with_max_frame_len(MAX_FRAME_LEN)
}

#[cfg(test)]
mod tests;
