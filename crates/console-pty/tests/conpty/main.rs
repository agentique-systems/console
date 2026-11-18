//! ConPTY evaluation (WP M0-04; spec §5.3 "ConPTY caveat", §6.6, §13.2, §14.3 Spike E part 1).
//!
//! Every measurement runs against both builds — the pinned side-by-side pair and the in-box
//! implementation of the Windows build the test runs on — through a fixture program that
//! writes exact bytes, so that no shell influences the result.
//!
//! Where a build loses or rewrites something, the test asserts **what that build actually
//! does** (the tables in `passthrough.rs`), so a change in behaviour — a new pinned version, a
//! different Windows build — fails loudly instead of going unnoticed. The findings are written
//! up in `docs/progress/spikes/M0-04-conpty.md` and ADR-111.
//!
//! Measurements are also written to `<target>/tmp/conpty-measure/`.
#![cfg(windows)]

mod common;
#[path = "../shared/pinned.rs"]
mod pinned;
#[path = "../shared/proctable.rs"]
mod proctable;

mod followups;
mod lifecycle;
mod load;
mod passthrough;
mod throughput;
