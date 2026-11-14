//! Client side of the Console IPC (spec §6.5, §6.7; ADR-017).
//!
//! Shared by the GUI, the CLI, and tests: connect to the per-user daemon for a release
//! channel (starting it on demand), complete the handshake, send requests, and receive
//! stream events. The API is blocking and runtime-agnostic, so the GUI can drive it from
//! GPUI background tasks without Tokio. Implemented by WP M0-06.
