//! The session engine of a session host (spec §6.3, §14.1 `console-session`).
//!
//! Each kernel session runs in a session host process (`apps/console-host`) that owns its
//! pseudoterminal, its containment, its kernel channel, and one emulator instance (spec §5.1,
//! §6.3, D-04). This crate holds what that process does that is not I/O:
//!
//! * [`engine`] — the [`Engine`]: pseudoterminal bytes in order through the marker scanner and
//!   the emulator into reliable, sequenced output lines of their stream (a run, the start-up
//!   output, or a burst of background output, spec §4.5) held until acknowledged within the
//!   8 MB budget; the host's side of the kernel channel of a Full-level kernel (start, hello,
//!   runs and their verified markers, fallback, spec §4.2–§4.4); a Prompt-level kernel (runs
//!   typed at its prompt, unverified boundaries from its prompt markers); live screens of the
//!   running run only while watched, with its title and directory; input events into bytes (a
//!   Full run's once its start marker arrived); resize, interrupt, terminate, kill;
//!   and the host half of host protocol 1.3 (handshake, `status`, reliability, credit, OSC 52
//!   writes as the daemon's verdict lets them, CROP items and assets in the reliable sequence,
//!   path questions answered for a session that is no WSL2 session). Sans I/O: the driver feeds
//!   it and carries out its [`Action`]s.
//! * [`convert`] — the emulator's lines and screens in the domain's types.
//! * [`osc`] — titles and working directories that programs report (OSC 0/2/7/9;9), and what
//!   they ask of the clipboard (OSC 52: reads denied, writes decoded for the daemon).
//! * [`input`] — input events into bytes with the terminal's modes of the moment, through the
//!   key encoder of `console-terminal` (ADR-105).
//!
//! The emulator library is chosen by `console-terminal`'s features (spec §5.7); the engine is
//! generic over [`console_terminal::VtScreen`]. The daemon's side of the protocol is
//! `consoled::hosts`; the daemon never depends on this crate (spec §14.2).

pub mod convert;
pub mod engine;
pub mod input;
pub mod osc;

pub use engine::{
    Action, CropGate, CropTaken, Engine, Frame, Integration, KernelChannel, KernelPhase,
    ProtocolError, WriteCredit,
};
