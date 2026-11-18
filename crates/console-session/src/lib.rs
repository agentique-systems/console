//! The session engine of a session host (spec §6.3, §14.1 `console-session`).
//!
//! Each kernel session runs in a session host process (`apps/console-host`) that owns its
//! pseudoterminal, its containment, and one emulator instance (spec §5.1, §6.3, D-04). This
//! crate holds what that process does that is not I/O:
//!
//! * [`engine`] — the [`Engine`]: pseudoterminal bytes in order through the emulator into
//!   reliable, sequenced output lines held until acknowledged within the 8 MB budget, live
//!   screens only while watched, input events into bytes, resize, interrupt, terminate, kill,
//!   and the host half of host protocol 1.0 (handshake, `status`, reliability, credit). Sans
//!   I/O: the driver feeds it and carries out its [`Action`]s.
//! * [`convert`] — the emulator's lines and screens in the domain's types.
//! * [`input`] — committed text and pastes into bytes (the key encoder joins in M1).
//!
//! The emulator library is chosen by `console-terminal`'s features (spec §5.7); the engine is
//! generic over [`console_terminal::VtScreen`]. The daemon's side of the protocol is
//! `consoled::hosts`; the daemon never depends on this crate (spec §14.2).

pub mod convert;
pub mod engine;
pub mod input;

pub use engine::{Action, Engine, Frame, KernelPhase, ProtocolError, WriteCredit};
