//! Daemon-side multiplexer (spec §6.2–§6.5): the layer between the PTY and the clients.
//!
//! - [`session`]: one terminal session — the PTY, its session engine, the lifecycle state
//!   machine, ordered input from several clients, resize authority, and backpressure
//!   (spec §6.2, §6.3, §6.4). Work package M1-17.
//! - [`publish`]: what subscribers are told about a session's block document — snapshots,
//!   sequence-numbered deltas, per-subscriber windows and widths, row fetches, coalescing for
//!   slow clients (spec §5.6, §6.5; protocol contract C-1.2). Work package M1-18.
//!
//! This crate has no GPUI and performs no IPC itself: `consoled` moves the messages. Nothing
//! here logs terminal output, command text, or marker payloads (spec §13).

pub mod publish;
pub mod session;
