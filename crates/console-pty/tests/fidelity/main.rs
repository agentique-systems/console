//! ConPTY fidelity suite (spec §5.8, §13.6 "Native Windows fidelity", §19.1 D-11, §19.2 Spike E
//! part 1).
//!
//! Every case runs through both builds: the pinned side-by-side pair (`console_pty::pin`) and
//! the in-box ConPTY of the Windows build the test runs on. A fixture program
//! (`src/bin/fidelity_fixture/`) writes exact bytes, cut into console writes exactly as the
//! case says, so that no shell influences the result. The output side looks for each sequence
//! between two text sentinels and records whether it arrived intact, altered (how), reordered,
//! or dropped.
//!
//! The tests assert **what each build actually does** (`findings.rs`), so a change in behaviour
//! (a new pinned version, another Windows build) fails loudly. The evidence is written to
//! `<target>/tmp/fidelity/` and summarized in `docs/progress/spikes/E1.md`.
//!
//! Run: `pwsh scripts/cargo-slot.ps1 nextest run -p console-pty -E 'binary(fidelity)'`.
#![cfg(windows)]

mod findings;
mod harness;
#[path = "../shared/pinned.rs"]
mod pinned;
mod probe;
#[path = "../shared/proctable.rs"]
mod proctable;

mod codepage;
mod input;
mod markers;
mod noise;
mod sequences;
mod volume;
